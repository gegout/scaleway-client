# Inference snap appliances

An inference snap appliance is a Canonical inference snap turned into a
reusable snapshot: a GPU (or CPU) instance starts from it on demand and
serves an authenticated, OpenAI-compatible endpoint a few minutes later,
with no installation and no model download.

The name of the snap is all a build needs:

```
scaleway-client inference-snap build nemotron-3-nano --dry-run
scaleway-client inference-snap build nemotron-3-nano
scaleway-client inference-snap deploy --artifact nemotron-3-nano
```

Nothing in the code is specific to one snap. A manifest
(`appliances/nemotron-3-nano.toml`) is needed only when the defaults
do not fit.

**Status (13 December 2026).** Validated live for two snaps: `smollm2` on
a CPU instance and `qwen3-6` on an L4 GPU, each built, snapshotted,
restored, deployed, used with its key and certificate, and destroyed
(`docs/live-validation.md`, section 6). What is still unproven is listed
under [Not verified live](#not-verified-live).

## What the client knows about a snap

From the inference snaps documentation, read on 13 December 2026
([list of snaps](https://documentation.ubuntu.com/inference-snaps/reference/snaps/),
[network ports](https://documentation.ubuntu.com/inference-snaps/reference/network-ports/)):
the name, the title and the two reserved ports of 25 snaps
(`crates/application/src/inference_snaps.rs`; `inference-snap snaps` prints
them). The first port is the snap's API; the second is reserved.

From the installed snap, at build time, as the documentation says to: the
engines (`list-engines`), the engine it selects for the hardware
(`use-engine --auto`), the base URL (`status`) and the model identifier
(`GET /v1/models`). These are recorded in the snapshot metadata. The
documentation does not list engine names or model identifiers per snap, so
none are stored in the client.

Two consequences:

- A snap that is not in the registry (for example `smollm3`) is built
  the same way: the recipe reads its port from the installed snap and
  leaves it unchanged. Add `--channel beta` when the store has no stable
  release.
- A snap that does not serve chat completions (`nomic-embed-text-v1-5`,
  `whisper-asr`) is refused: the validation is a chat completion.

## What is built

```
External OpenAI-compatible client
              |
   Authenticated API                     nginx: bearer token, no buffering
   HTTPS :443  (or HTTP :80)             (SSE), long timeouts
              |
            nginx
              |
   Inference backend :<api port>         the snap's API on its documented
                                         port, loopback only

   Second snap port :<reserved port>     loopback only
```

- **The public port is fixed by the transport.** HTTPS on port 443 by
  default; plain HTTP on port 80 when `allow_plain_http = true`. There is
  no other choice of port.
- **HTTPS certificate.** By default each instance generates its own
  certificate for its public address (an end-entity certificate, valid 825
  days). Its private key never leaves the instance. The client returns the
  certificate with the API key, and trusts exactly that certificate for
  its own checks and for `chat`; verification is never switched off. A
  certificate of your own can be supplied with `[network.tls]`.
- nginx and the snap service start at boot.
- `ufw` allows SSH and the public port only (unless `firewall = "none"`).
- The snap keeps its documented port and is bound to `127.0.0.1`.

## API key

There is no API key to configure.

- The client generates a key (256 random bits) when a build starts, and a
  new one for every deployment. A runtime that is reused keeps its key.
- The key is returned to whoever asked: in `access` of the build result
  (when a runtime stays up) and of the deploy result, on the CLI and over
  MCP. Later: `inference-snap show <name> --show-key`, or
  `inference_snap_status` with `show_api_key`.
- `access` holds `endpoint`, `model`, `api_key` and, with a generated
  certificate, `tls_certificate_pem` and `tls_certificate_sha256`.
- The key is **never in the snapshot**: the recipe removes it before the
  capture, together with the certificate and its private key.
- On this machine it is kept in
  `~/.config/scaleway-client/generated-keys/` (directory 0700, one file of
  mode 0600 per runtime). It is not written to the state database, the
  journal, the audit trail, a log or a stored operation result; a replayed
  result reads it from that directory again.
- It is deleted when the runtime is destroyed.

Use from a client:

```
curl --cacert appliance.pem https://<address>/v1/models \
  -H "Authorization: Bearer <api_key>"
```

## Workflow

`inference-snap build` runs these phases. Each one reuses an existing use case;
the builder adds no cloud client of its own.

| # | Phase | Done by |
|---|---|---|
| 1 | Validate the request or manifest, the recipe, the certificate references if any, and the upstream operations (server create, stop, delete; snapshot create, get). Nothing is created before this passes | `App::inference_plan`, `inference_preflight` |
| 2 | Budget gate, generate the API key of the build runtime, then provision: first hardware type that works, configured zone only, one attempt per type, a failed attempt cleaned up before the next | `Lifecycle::build` → `deploy` |
| 3 | Check the NVIDIA driver and GPU; install the snap; discover its commands, keys and engines; let the snap select its engine (or select the named engine and model); configure proxy, certificate, key, firewall | recipe `inference-snap-appliance` |
| 4 | Validate on the guest; reboot; validate again; validate from this machine through the public endpoint | `Lifecycle::validate_appliance` |
| 5 | Seal the image (key and certificate removed, machine identity reset), stop the instance, snapshot the boot volume | `Lifecycle::capture` |
| 6 | Boot a fresh instance from the snapshot, inject a new key, repeat phase 4, and require the same snap and model files as the build | `Lifecycle::deploy`, `finalize_restore`, `validate_appliance` |
| 7 | Mark the appliance `validated`, record the metadata, destroy both temporary instances and verify | `App::inference_capture_run` |

A snapshot is `validated` only after phase 6 passed. Until then it is
`captured`, and `inference-snap deploy` refuses it unless `--allow-unvalidated`
is given.

### Checks

On the guest (recipe): `gpu`, `engine`, `model_local`,
`weights_on_boot_volume`, `service`, `ports_local_only`, `firewall`,
`unauthorized_rejected`, `models`, `inference`, `streaming`,
`autostart_enabled`.

After the reboot: `reboot` (the boot ID changed), `autostart_after_reboot`
(every guest check passes with nothing started by hand),
`no_download_after_reboot` (the snap and model files are unchanged).

On a restored instance: `weights_match_build` (same files as the build).

From this machine: `external_models`, `external_unauthorized_rejected`,
`external_streaming`, `external_backend_closed`,
`external_management_closed`. With a generated certificate they run over
HTTPS and verify the certificate the guest reported. With a supplied
certificate and no `public_host` they are replaced by one `external_tls`
entry that says they were skipped, because that certificate cannot be
verified against a bare IP address.

## Build by snap name

`inference-snap build <snap>` makes the manifest itself:

| Value | Default | Override |
|---|---|---|
| Appliance name | the snap name | `--name` |
| Snapshot name | `<name>-root-v1` | a manifest |
| Zone | the zone of the profile | `--zone` |
| Image | `ubuntu_noble_gpu_os_13_nvidia`; with `--cpu`, `ubuntu_noble` | a manifest |
| Hardware, in order | `L40S-1-48G`, `H100-1-80G`; with `--cpu`, `POP2-4C-16G`, `POP2-8C-32G` | `--type`, repeated |
| Root volume | 200 GB; with `--cpu`, 60 GB | a manifest |
| Transport | HTTPS on port 443 | `--allow-plain-http` (HTTP on port 80) |
| SSH key | `~/.ssh/scaleway-client_ed25519`, then `~/.ssh/id_ed25519` | `--ssh-key` |

These defaults are starting points that the build verifies, not facts. The
hardware default is deliberately large: whether a model fits a smaller GPU
is known only by running it.

## Manifest

```toml
[environment]
name = "nemotron"              # appliance name; also the environment to deploy
version = "1.0"

[compute]
zone = "fr-par-2"              # never changed by the fallback
architecture = "amd64"
image = "ubuntu_noble_gpu_os_13_nvidia"   # provider label, used as given
instance_types = ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"]   # ordered

[storage]
size_gb = 200                  # root volume; the weights live on it
snapshot_name = "nemotron-root-v1"
protect_snapshot = true

[inference]
snap = "nemotron-3-nano"       # the only required key of this section

[network]
# allow_plain_http = true      # HTTP on port 80 instead of HTTPS on 443

[ssh]
user = "root"
key_ref = "~/.ssh/id_ed25519"

[lifecycle]
cleanup_on_failure = true
cleanup_after_capture = true
validate_snapshot_restore = true
reboot_validation = true
```

Other keys:

| Key | Meaning |
|---|---|
| `environment.profile`, `environment.description` | Profile (default profile when absent) and free text |
| `compute.potential_instance_types` | Types believed compatible. Recorded as potential, never as validated |
| `inference.channel`, `inference.revision` | Channel, or a pinned snap revision |
| `inference.model` | A model identifier. The build then fails unless `/v1/models` lists exactly it. Absent: the model the snap serves is recorded |
| `inference.backend_port`, `management_port` | Normally absent. For a snap the registry does not list, the port is read from the installed snap. A value given here is *set* on the snap, which can ask for confirmation and hang |
| `inference.engine` | `auto` (default) or an engine name the snap lists |
| `inference.gpu` | `nvidia` (default) or `none` for a CPU-only appliance |
| `inference.nvidia_userspace` | `auto` (default) or `skip`. See below |
| `inference.request_timeout_seconds` | Proxy read and send timeout. Default 3600 |
| `inference.min_free_disk_gb` | Free disk required before install. Default 40 |
| `network.listen_address` | IPv4 address nginx binds. Default `0.0.0.0`. Give a private-network address to keep the API off the public interface |
| `network.firewall` | `ufw` (default) or `none` |
| `network.allow_plain_http` | `true`: plain HTTP on port 80 (recipe version `1`). Default: HTTPS on port 443 with a generated certificate (version `1-tls-selfsigned`) |
| `network.tls.certificate_ref`, `private_key_ref` | A PEM certificate and key of your own, as secret references, still on port 443 (version `1-tls`) |
| `network.tls.public_host` | Name the certificate is valid for, used by the external checks |
| `ssh.port` | Default 22 |

Rules the manifest must meet, checked before anything runs: the snap
ports, the public port and the SSH port differ; `authentication.type`, if
given, is `bearer`; `allow_plain_http = true` and `[network.tls]` are not
combined; the snapshot name is 1 to 63 letters, digits, dots, dashes or
underscores; unknown keys are rejected. `inference.public_port` and
`authentication.credential_ref` no longer exist and are rejected as
unknown keys.

**Secret references** are used for a supplied certificate only.
`file:<key>` is a key of the protected secrets file (`[secrets]
protected_file`, mode 0600); `keyring:<service>/<account>` is the OS
keyring; a bare name means `file:<name>`.

### Values that need verification

The manifest is trusted for nothing the build can check:

| Value | How it is verified |
|---|---|
| Image label | Used as given. An unknown label fails at provisioning; the attempt is cleaned up |
| Hardware compatibility | By running: a type is `validated` only when a validation passed on it |
| Snap commands and flags | Read from the snap's own `--help`. A missing `use-engine --assume-yes` (or `use-model`) fails explicitly; no prompt is ever answered blindly |
| Configuration keys | Read from `<snap> get`. `webui.http.port` is set only when the snap lists it |
| Engine | Must appear in `<snap> list-engines` when named. For `gpu = "nvidia"` a CPU engine fails the `gpu` check |
| Model identifier | Read from `/v1/models`. When `inference.model` is given, the list must contain exactly it |

**Ports.** Canonical reserves two ports per snap
([network ports reference](https://documentation.ubuntu.com/inference-snaps/reference/network-ports/));
Nemotron 3 Nano has 8330 and 8331. The recipe sets the snap's `http.port`
to that first port and `http.host` to `127.0.0.1`, and puts nginx on 443
or 80.

**NVIDIA userspace.** Scaleway GPU images ship a compute-only driver, and
snapd exposes the GPU to snaps only when the matching GL library exists
(found live on 12 December 2026 with `qwen3-6`). With
`nvidia_userspace = "auto"` the recipe installs the consistent `-server`
package set for the installed driver and reloads the modules, without a
reboot. `skip` leaves the image as it is.

## Commands

| Command | Effect | Notes |
|---|---|---|
| `inference-snap build <snap> --dry-run` | read | Validates and prints the plan. Creates nothing |
| `inference-snap build <snap>` | billable | The whole workflow. Rents two instances one after the other |
| `inference-snap build --manifest <file>` | billable | The same, from a manifest |
| `inference-snap build <snap> --no-capture` | billable | Stops after the build validation; the runtime keeps running and its key is printed |
| `inference-snap validate --env <name> [--reboot] [--deployment <id>]` | guest write | Validates a running runtime of the appliance |
| `inference-snap capture --env <name> [--skip-restore-validation]` | billable | Phases 5 to 7 on a validated build runtime |
| `inference-snap deploy --artifact <name>` | billable | `<name>` is the appliance name, the snapshot name or the snapshot ID. Prints the endpoint, the new API key and the certificate |
| `inference-snap deploy --artifact <name> --instance <label>` | billable | One more independent instance of the same snapshot, with its own address, key and certificate |
| `inference-snap destroy --env <name>` | destructive | Every runtime of the appliance, all instances included. The snapshot is kept |
| `inference-snap destroy --env <name> --delete-snapshot` | destructive | The same, then the snapshot is deleted permanently and the appliance removed from the catalog |
| `inference-snap list`, `inference-snap show <name>` | read | State and snapshot metadata |
| `inference-snap show <name> --show-key` | read | Endpoint, API key and certificate of each running runtime |
| `inference-snap snaps` | read | The documented snaps and their ports |
| `chat <name>` | paid inference | Chat with a deployed appliance |

MCP tools with the same behaviour: `inference_snap_status`, `inference_snap_build`,
`inference_snap_validate`, `inference_snap_capture`, `inference_snap_deploy`,
`inference_snap_destroy`. Skill: `skills/inference-snap-builder/SKILL.md`.

Two environments are registered per appliance: `<name>-build` (base image
plus recipe) and `<name>` (snapshot plus chat endpoint). Their runtimes are
ordinary deployments: `instance status`, `cleanup` and the supervisor see
them.

## Snapshot metadata

`inference-snap show <name>` returns the record. The `artifact` part holds:

- snapshot ID, name, size, project and zone;
- image label; `image_id` is `null` (the provisioning port resolves the
  label and does not report the ID);
- OS and version, architecture, kernel, NVIDIA driver, GPU name;
- snap name, channel, revision and version; engine; model identifier;
- `model_checksum`: SHA-256 of the largest snap file (the weights), when
  the guest could compute it; `weights_fingerprint` of all snap files;
- `validated_hardware`: types a validation passed on;
  `potential_hardware`: the other types of the manifest, not proven;
- endpoints and the names of the health checks;
- build date; protection and retention policy.

The record also keeps both validation reports (every check with its
detail), the manifest, and the last error. The snapshot is a normal entry
of the artifact catalog too (`artifact list`), protected by default.

## Safety

Enforced in code, not in instructions:

| Rule | Where |
|---|---|
| One zone; ordered fallback; a failed attempt cleaned up before the next | `Lifecycle::deploy` (INV-1, INV-7) |
| Every created resource is journaled before and after the call | `Lifecycle` journal |
| An interrupted run is reconciled before any new provisioning | `Lifecycle::reconcile` (INV-2) |
| A protected snapshot is never deleted; `inference-snap destroy` has no snapshot deletion at all | `SnapshotDeleter` is a separate port (INV-3) |
| Only resources the client owns are touched | marker and journal ownership proof |
| Every billable step passes the budget gate | `authorize_environment`, `authorize_storage` |
| A snapshot is never rebuilt in place | `inference_snap_build` refuses an existing `snapshot_name` |
| Temporary runtimes are destroyed after validation, and absence is verified | `inference_capture_run` |
| What could not be verified absent is reported, with the recovery command | `CleanupIncomplete` error, `remaining` in every report |
| No secret in manifest, state, journal, audit or logs | references only; values reach the guest on stdin or in a 0600 file |
| The generated API key leaves the client in one place only | `App::inference_access`, added to an answer after the operation result was stored without it |
| Certificate verification is never switched off | the client trusts exactly the certificate the guest reported (`InferenceEndpoint::trusted_certificate_pem`) |

On failure: with `cleanup_on_failure = true` the runtimes are destroyed and
the error says so. Otherwise the runtime is kept and the error names
`scaleway-client inference-snap destroy --env <name>`. A snapshot that failed its
restore validation is kept as evidence, unvalidated and still protected.

## Not verified live

- **Plain HTTP on port 80** and **a supplied certificate** (`[network.tls]`).
  Both live runs used HTTPS with the generated certificate.
- **Other snaps.** Only `smollm2` and `qwen3-6` ran. The parsers of
  `<snap> --help`, `<snap> get` and `<snap> list-engines` worked on both;
  another snap may lay them out differently and then fails explicitly.
- **The default hardware** (`L40S-1-48G`, `H100-1-80G`). Qwen 3.6 was
  built on `L4-1-24G`, named with `--type`.
- **`arm64`** in this workflow. (Hardware fallback ran live: L4 quota,
  then L40S.)
- **Parallel `inference-snap` deployments** since the fix of 13 December
  2026. The fix was proven live with six parallel `instance create`
  processes, which use the same provisioning path, not with appliances.
- **Provider security groups.** The recipe configures `ufw` on the guest.
  The project's default security group let port 443 through; a stricter
  one makes `external_models` fail and say so.
- **Snap refreshes.** snapd may refresh the snap on a running instance;
  `no_download_after_reboot` would then fail. Pin `inference.revision` to
  avoid it.

See also `docs/installers.md` (recipe steps and their sources).
