# Live validation report

Date: 12 December 2026. Zone: fr-par-2. Upstream: `scw` 2.68.0 (snap
`tingdahl-scw`). Authorized test budget: 10 EUR. Every resource below was
created by `scaleway-client` and deleted afterwards.

**End state:** no server, volume, snapshot, IP or test security group
remains in fr-par-1, fr-par-2 or fr-par-3 (checked with `scw` directly).
The IAM SSH key `scaleway-client` created earlier today is still
registered; it is free.

**Cost:** see section 5. Provider-reported compute, network and volume
charges for the whole day, both sessions, were 0.93 EUR when this was
written. Billing is delayed, so the final figure will be higher.

## 1. Validated live

| Area | What ran | Result |
|---|---|---|
| Schema migration | Existing version 1 state database opened by the new binary | Migrated to version 2; four earlier deployments still readable |
| Catalog | `catalog import catalog/`, `search`, `register`, `remove` | 11 example entities registered; removal refused while an instance referenced the entry |
| Estimate | `service estimate` | Real availability and hourly rates per candidate, with the budget decision |
| Deploy from a clean image | `service deploy` of nginx in a Docker container on PLAY2-PICO | Ready and HTTP 200 in 74 s; Docker installed by the engine |
| Reuse | Second `service deploy` of the same service | Returned the running instance, `reused: true` |
| Execution | `service exec` with argv, with a script, with plain environment variables | Correct output and exit codes |
| Jobs | `service job start`, `status`, `logs`, `cancel`, `remove`, `list` | A detached job ran to `succeeded` after the SSH session ended; a persistent job ran as a systemd unit (`active`), was cancelled and removed |
| File transfer | `service upload`, `service download` | Round trip byte-identical |
| Tunnel | `service tunnel` to the container port and to the inference API | HTTP 200 through the tunnel; closed when the command ended |
| Suspend and resume, stop mode | `service suspend`, `service resume` | Server stopped in 17 s; reconcile reported it as `suspended`, not as a fault; resumed healthy in 34 s with its data |
| Suspend and resume, release mode | Supervisor idle suspension, then `service resume` | Snapshot taken, server, volume and IP deleted; resumed from the snapshot, healthy in 19 s |
| Retained data | `service destroy` without, then with `--delete-retained` | Snapshot kept and reported as still billing; deleted only with the flag |
| Hardware fallback | Candidates STANDARD3-X32C-128G then PLAY2-PICO | First attempt failed with the real error `resource STANDARD3-X32C-128G is out of stock`, classified `capacity`, cleaned up; second candidate became ready |
| Budget-driven choice | H100-1-80G listed first under a 1.50 EUR/h ceiling | Skipped at the budget stage with the reason; nothing provisioned for it |
| Budget refusal | Agent budget already exceeded | `service deploy` and `service resume` refused, exit code 6, nothing provisioned |
| Budget enforcement during execution | `supervisor once --dry-run`, then `supervisor once` | Dry run planned and changed nothing; the real tick stopped the running instance and wrote two notifications |
| Idle suspension | Service with `idle_timeout_secs = 60` | Suspended by the next tick, with the residual cost stated |
| Interrupted deployment, during install | `kill -9` 14 s into a deploy | Supervisor reported the instance as interrupted with a recovery command; `service destroy` removed the runtime |
| Interrupted deployment, during boot | `kill -9` 5 s into a deploy | `cleanup --dry-run` reported the pending cleanup; `cleanup` deleted the half-built server and volume; the supervisor marked the instance failed |
| MCP-driven provisioning | `service_deploy` with `wait: false` over stdio, polled with `get_operation_status` by request ID, then `service_execute`, `service_status`, `budget_status` | Operation `succeeded`; the instance was attributed to the MCP agent name |
| Upstream discovery | `resource discover` against the real server | 1186 tools, 469 read-only, 668 denied by default |
| Delegated management | Create, update, delete of a security group through `resource manage`; `--dry-run`; a denied IAM tool | All three mutations executed and audited; ownership recorded at creation; `iam_api-key_list` refused by policy |
| Audit | `budget audit` | Budget decisions, service operations and delegated mutations recorded with the acting agent |
| Inference snap, deployment and consumption | Declarative application (`snaps`, one step, HTTP health check) on POP2-4C-16G | `gemma3` installed, CPU engine and model selected with `--assume-yes`; `/v1/models` healthy; a chat completion returned a reply (30 tokens); model list read through a tunnel |
| Anbox Cloud Appliance, up to the gate | `env build` with the `anbox-cloud-appliance` recipe on POP2-4C-16G | Preflight, Ubuntu Pro attach (token on stdin, attach file removed), entitlement check, `anbox-cloud` enabled, appliance snap 1.31.0 installed. Then the recipe stopped at the designed gate `configure.prepare_node` |
| Agent installer | `agent install --dry-run` for all five targets on this host | Correct plan for each; nothing written |

### Ubuntu 26.04 as the default base (added later the same day)

Scaleway publishes `ubuntu_resolute` (Ubuntu 26.04). It is now the default
base image: a service or environment with no `[base]`, and `instance create`
with neither `--image` nor `--snapshot`, boot it.

| What ran | Result |
|---|---|
| `instance create` with no image, PLAY2-PICO | Booted Ubuntu 26.04.1 LTS, kernel 7.0.0; SSH and `instance exec` worked |
| `web-demo` on `ubuntu_resolute` | Docker 29.1.3 installed from the archive, nginx container healthy in 75 s |
| `inference-gemma-cpu` on `ubuntu_resolute`, POP2-4C-16G | `gemma3` snap installed, CPU engine and model selected, chat completion returned |

Two examples keep Ubuntu 24.04 on purpose: `anbox-appliance` (the appliance
recipe accepts 22.04 and 24.04 only) and `inference-gemma` (Scaleway has no
26.04 GPU image; its GPU images are `ubuntu_noble_gpu_os_12` and
`ubuntu_noble_gpu_os_13_nvidia`).

### Four catalog services (added later the same day)

Each was first worked out by hand on a scratch instance, then deployed from
its manifest in `catalog/` on a clean instance, verified, suspended, resumed
and verified again.

| Service | Instance, base | From the manifest | Verified |
|---|---|---|---|
| `k8s-nginx` | POP2-4C-16G, Ubuntu 26.04 | Ready in about 2 min | `k8s` snap 1.36.8, cluster `ready`, node `Ready`, 2 nginx pods `Running`, HTTP 200 on the public NodePort 30080; healthy again after suspend and resume |
| `smollm2-cpu` | POP2-2C-8G, Ubuntu 26.04 | Ready in 2 to 8 min | Model `smollm2-135m` on the CPU engine; after suspend and resume, a chat completion through `service tunnel` answered "The capital of France is Paris" |
| `qwen36-gpu` | L4-1-24G, `ubuntu_noble_gpu_os_13_nvidia` | Ready in about 15 min (21.5 GB model) | Model `qwen3.6-35b-a3b` on the NVIDIA engine, 21.5 of 23 GB VRAM used, correct answer in about 2.5 s; after suspend and resume (a reboot), healthy and answering through `service tunnel` |
| `anbox-hello` | POP2-4C-16G, Ubuntu 26.04 | Ready in about 16 min | Appliance 1.31.0 `ready`; Hello World APK built on the instance; Android 15 instance running with `com.example.hello/.MainActivity` as the foreground activity, its log line present and "Hello World" on screen; dashboard HTTP 200; after suspend and resume a new Android instance ran the app again |

Findings from this work:

- **GPU driver and snaps, resolved.** The fix for the limitation recorded
  below is in `qwen36-gpu`: install one consistent NVIDIA 580 package set
  including `libnvidia-gl-580-server`, then unload and reload the kernel
  module. No reboot. After that the snap sees the GPU.
- **Qwen 3.6 fits an L4.** The snap offers one model, 35B, which uses
  21.5 GB of the L4's 23 GB.
- **Anbox supports Ubuntu 26.04.** The appliance's own prepare-node script
  says kernel 7.0 includes the modules it needs. Images are listed as
  `available` shortly after `init`; the first use downloads them.
- **Android 15 refuses apps that target an SDK level below 24.** The test
  app targets 34.
- **`amc exec` reads standard input.** In a script delivered on standard
  input it swallows the rest of the script unless its input is redirected
  from `/dev/null`. The manifests do that.
- **Ubuntu Pro attachments.** One failed Anbox deployment was cleaned up by
  the client before the machine could be detached, so one attachment of the
  owner's token may still be counted until Canonical expires it. The other
  test machines were detached before they were destroyed.

## 2. Not validated live

| Area | Why |
|---|---|
| Inference snap on a GPU, through the built-in `inference-snap` recipe (the declarative `qwen36-gpu` service does work, see above) | Three attempts on an L4 with `ubuntu_noble_gpu_os_12`. The snap installed but reported 0 MiB of VRAM and selected no model. Cause: the image has a compute-only NVIDIA driver (no `libnvidia-glcore`), and snapd exposes the host driver to snaps only when that library exists in the version of the loaded kernel module (580.178.04). That package version is no longer in the Ubuntu archive; the candidate is 580.196.07, which does not match the module. Fixing it needs a full driver upgrade and a reboot, or another base image. Not a defect of this client. Each failed attempt cleaned up after itself |
| Anbox initialization and use | Gated by design: the recipe does not pipe a script generated on the guest into a root shell. The operator must apply the prepare-node script and set `node_prepared=yes` |
| Zone fallback | No capacity failure occurred for an image-based service across a whole zone |
| Secret injection into `service exec` | Blocked by the session's safety check when the test would have sent a real secret to a guest and echoed part of it. Covered by tests with fakes. The Anbox run did prove secret delivery on stdin |
| Refusal to change a foreign resource | Blocked by the session's safety check (the test would have attempted a delete of the default security group). Covered by tests with fakes |
| `supervisor run` as a long-lived loop, `supervisor install` | Only single ticks ran. The systemd unit was not installed on this host |
| `agent install` without `--dry-run` | Not run: it changes the owner's agent configuration, which is done only on request |
| Budget actions `reduce_concurrency` and `release_runtime` | Not exercised live; covered by tests with fakes |
| Provider-reported cost in budgets | The reported figure was read, but no budget decision depended on it during the tests |

## 3. Defects found live and fixed

| Finding | Fix |
|---|---|
| A deploy killed while provisioning left its budget reservation; it counted against `max_instances` for two hours | The supervisor releases the reservations of a service when it settles that service's interrupted instance. Test `sup_a_crashed_deploy_s_reservation_is_released_when_its_instance_is_settled` |
| The GPU image's default root volume left 12 GiB free; the inference snap needs 20 | `[base] disk_gb` on services and environments sizes the root volume of an image boot (`root-volume=sbs:<N>GB`, proven live with 40, 60 and 80 GB). Test `build_01_an_image_boot_can_size_its_root_volume` |
| The inference recipe judged health before the model was loaded | `validate` polls `/models` up to 60 times, 10 s apart |
| `pro status` and `pro api` print one JSON line longer than the bound on guest output; it arrived cut and the Anbox recipe could not parse it | A fixed probe program, sent on standard input, reduces the output on the guest to the fields the recipe reads |
| The supervisor's recovery hint named a command that does not exist | Corrected to `instance list` |

## 4. Observations for operators

- Stock levels reported by the product listing are not reliable in either
  direction. `STANDARD3-X6C-24G` and `L40S-1-48G` were listed out of stock
  and were created; `STANDARD3-X32C-128G` was listed out of stock and
  failed at start. The client treats the listing as a hint and the real
  error as the truth.
- The inference snap's API listens on loopback. The endpoint URL shown for
  the service uses the public IP and is not reachable from outside. Use
  `service exec` or `service tunnel`.
- The snap's own help shows `--assume-yes` for `use-engine` and
  `use-model` (snap `gemma3` 2.0.0). The built-in recipe still gates
  `engine` and `model`; a declarative application step can call them, as
  `catalog/application-inference-gemma-cpu.toml` does.
- A service's SSH key must be registered in the project's IAM before the
  instance boots.
- After the Anbox test the machine was detached from Ubuntu Pro
  (`pro detach`) before it was destroyed.

## 5. Cost

Provider-reported for December 2026, read with `scaleway-client costs` at
the end of the tests (amounts in EUR, excluding tax):

| Line | Amount |
|---|---|
| Compute / STANDARD3-X6C-24G | 0.47 |
| Compute / POP2-4C-16G | 0.15 |
| Compute / PLAY2-PICO | 0.10 |
| Compute / L40S-1-48G (first session) | 0.05 |
| Compute / L4 | 0.04 |
| Network / Zonal Flexible IP | 0.07 |
| Storage / Block Storage Volume | 0.05 |
| Subtotal attributable to today's tests, both sessions | 0.93 |
| Storage / Block Snapshot (the Nemotron snapshot that existed before, deleted today) | 2.73 |

The L4 ran for about 15 minutes in total over three attempts and the
second POP2 run is not fully reported yet, so the final total for the
tests will be higher than 0.93 EUR. It stays far below the 10 EUR budget.
The STANDARD3 line is larger than its running time times the listed rate
suggests; the reason is not known.

## 6. Inference snap appliances (13 December 2026)

Authorized by the owner for two snaps, one on a GPU and one CPU only. All
runs in `fr-par-2`, HTTPS on port 443 with the generated certificate.

| Appliance | Snap | Instance | Engine and model (read from the snap) | Snapshot | Result |
|---|---|---|---|---|---|
| `smollm2` | `smollm2` | `POP2-2C-8G`, `ubuntu_noble` | `cpu`, `smollm2-135m` | `smollm2-root-v1` (60 GB), `0d54fb53-8959-4bed-b62d-6bb3cfd99887` | validated |
| `qwen3-6` | `qwen3-6` | `L4-1-24G`, `ubuntu_noble_gpu_os_13_nvidia`, driver 580.196.07 | `nvidia-gpu`, `qwen3.6-35b-a3b` | `qwen3-6-root-v1` (200 GB), `a23930c4-0948-45e6-9a37-df3e64f47e51` | validated |

What ran, for each:

- `inference-snap build <snap>`: provision, install, engine selection by
  the snap, proxy, generated certificate, generated key, firewall; the
  twelve guest checks; a reboot and the same checks again; the external
  checks from this machine over HTTPS with the certificate the guest
  reported; sealing; snapshot; a fresh instance from the snapshot with a
  new key; the same validation again; registration; verified cleanup of
  both instances. Qwen 3.6 did all of it in one command in 27 minutes.
  SmolLM2 did it as `build --no-capture`, `validate --reboot`, `capture`.
- `inference-snap deploy --artifact <name>`: 61 seconds for SmolLM2, 112
  seconds for Qwen 3.6, validation included. The answer carried the
  endpoint, a new API key and the certificate.
- From this machine with plain `curl`: 401 without the key; a TLS error
  (curl exit 60) without the returned certificate; a chat completion with
  both ("Paris" from Qwen 3.6, 67 tokens per second on the L4).
- `chat smollm2` through the client, using the stored key and certificate.
- `inference-snap destroy`: verified clean; the snapshot kept; the key
  file removed.
- `catalog search inference --kind artifact` lists both snapshots as
  inference snap appliances with their deploy command.

Defects these runs found, all fixed and covered by a test:

| Defect | Fix |
|---|---|
| The SSH layer shortens each output line to 600 characters for display. The model list (671 bytes of JSON on one line) was cut, so the recipe saw no model | `GuestCommand::machine_output`: output a recipe parses is returned whole. Also applied to the older `inference-snap` recipe |
| The external streaming check counted answer text only. Qwen 3.6 is a reasoning model and spent the 64 tokens of the check on reasoning | `ChunkSink::on_reasoning`: streamed reasoning counts as streaming and never enters the answer |
| After a reboot the port check ran before the server had loaded its 21 GB model and found nothing on the backend port | The check waits for the backend port, within the startup timeout |

Each failed attempt destroyed its instance and verified it; the inventory
was empty after every failure. Hardware fallback did not trigger: the
first type was in stock each time.

Not proven by these runs: plain HTTP on port 80; a supplied certificate;
`arm64`; a snap outside the registry; the default hardware list (`L40S`,
`H100`); the MCP path against the real cloud (the same facade methods ran
through the CLI).

Cost. Compute is estimated from run times, not provider-reported yet:
about 75 minutes of `L4-1-24G` and about 75 minutes of `POP2-2C-8G`,
roughly 1 to 1.5 EUR in total. What remains and bills: the two protected
snapshots, 260 GB together. At the rate of this month's provider-reported
snapshot line that is about 0.3 EUR per day (estimate). No server, volume
or IP remains.

## 7. Eight instances from two snapshots, throughput, and removal (13 December 2026)

Authorized by the owner. Four instances of each appliance snapshot were
deployed with `inference-snap deploy --artifact <name> --instance <1..4>`,
each with its own address, API key and certificate.

| Instances | Hardware | Model |
|---|---|---|
| `smollm2-1` to `smollm2-4` | `POP2-2C-8G` (2 vCPU) | `smollm2-135m`, engine `cpu` |
| `qwen3-6-1`, `qwen3-6-3` | `L4-1-24G` | `qwen3.6-35b-a3b`, engine `nvidia-gpu` |
| `qwen3-6-2`, `qwen3-6-4` | `L40S-1-48G` | the same snapshot, built on an L4 |

The project's quota is two L4 servers, so the third and fourth Qwen
instances fell back to the next type. This is the first live run of the
hardware fallback.

Prompt: "describe the History of France", one streamed request per
instance, all eight at the same time, from this machine over HTTPS.
Tokens are the server's `usage.completion_tokens`; the rate is measured
from the first streamed token to the last. Qwen 3.6 is a reasoning model:
its tokens include the reasoning.

| Instance | Hardware | Tokens | First token | Total | Tokens per second |
|---|---|---|---|---|---|
| `qwen3-6-1` | L4 | 3081 | 0.13 s | 47.2 s | 65.4 |
| `qwen3-6-3` | L4 | 2991 | 0.13 s | 45.2 s | 66.3 |
| `qwen3-6-2` | L40S | 2892 | 0.12 s | 18.7 s | 155.5 |
| `qwen3-6-4` | L40S | 3214 | 0.12 s | 20.8 s | 155.4 |
| `smollm2-1` | 2 vCPU | 341 | 0.05 s | 3.6 s | 95.4 |
| `smollm2-2` | 2 vCPU | 1052 | 0.05 s | 14.4 s | 73.2 |
| `smollm2-3` | 2 vCPU | 341 | 0.05 s | 3.7 s | 93.5 |
| `smollm2-4` | 2 vCPU | 708 | 0.04 s | 8.5 s | 83.9 |

A first run with a limit of 1024 tokens gave the same rates (L4 66 to 67,
L40S 157, SmolLM2 88 to 108); there Qwen spent the whole limit on
reasoning and wrote no answer, and the two L4 instances needed 4.5 s for
the first token after idling. One request per instance: these are
single-stream figures, not a load test. SmolLM2 answers fluently and
inaccurately, as expected from a 135M model.

Defects found and fixed, each with a test:

| Defect | Fix |
|---|---|
| One snapshot could back only one runtime | `deploy --instance <label>`: one environment, key and certificate per label |
| A quota on one server type stopped the deployment instead of trying the next type | A quota that names a server type (`cp_servers_type_...`) is treated like no stock of that type; any other quota still stops |
| The L40S is listed as `x64`, the snapshot as `x86_64`: judged incompatible | Architecture names are compared by meaning |
| A protected appliance snapshot could not be deleted at all | `inference-snap destroy --env <name> --delete-snapshot` |

Found and **not fixed**: several client processes that provision at the
same moment disturb each other. Of eight parallel deployments, three
succeeded; four were refused with "ambiguous ownership" because they saw
servers of the other processes before those were recorded, and one lost
its server while booting. Nothing was left behind, and the same
deployments succeeded one after the other.

**Fixed afterwards (13 December 2026) and run live again.** Cause: a
deployment holds the lease of its own environment only, but before
provisioning it repaired every unfinished deployment it could see,
including those another live process was in the middle of (it deleted a
neighbour's booting server), and it compared the inventory with ownership
markers read before the neighbours recorded theirs. Now an unfinished
deployment of another environment is repaired only if that environment's
lease can be taken; a live holder means it is in progress and it is left
alone, by a deployment and by the `cleanup` command alike. Markers are read
after the inventory. Tests `conc_02_*` run six processes at once and fail
without the fix with the error seen live. Live check after the fix: six
separate client processes ran `instance create` (`PLAY2-PICO`) at the same
moment; all six were ready 10 seconds later, each owned by its own
deployment. Six parallel `env destroy` then removed them; no server,
volume or IP was left, and `cleanup --dry-run` reported nothing ambiguous
or unresolved. Cost: a few cents (estimate).

Teardown: `inference-snap destroy --env <name> --delete-snapshot` for both
appliances destroyed the eight instances (all verified clean), deleted
both snapshots permanently and removed the appliances and their twelve
environments from the catalog. Afterwards `fr-par-2` holds no server,
volume, IP or snapshot, and no generated key remains on this machine.

Cost of this section, estimated from run times: about 25 minutes of two
L4, 5 to 10 minutes of two L40S and about 20 minutes of four CPU
instances, roughly 1.5 EUR. Nothing bills any more.

## 8. SmolLM3, a snap outside the documentation, on three GPU types (13 December 2026)

Authorized by the owner. `smollm3` (https://snapcraft.io/smollm3, beta
channel only, revision 2, version 2.0.0-beta.18+3b5e2f2) is not in the
inference snaps documentation. Built with
`appliances/smollm3.toml` on `L4-1-24G`: the whole workflow in
10.5 minutes. Read from the snap: engine `nvidia-gpu`, model `smollm3-3b`,
API port 8366. Snapshot `smollm3-root-v1` (100 GB),
`aad8d779-d31f-47fa-a85f-7c4541978103`, validated by a restore.

The snapshot was then deployed three times with
`inference-snap deploy --artifact smollm3 --instance <label> --type <type>`
and each instance passed its validation.

Prompt "describe the History of France", one streamed request per
instance, three runs, limit 2048 tokens. Rate from the first streamed
token to the last, tokens from the server's `usage.completion_tokens`.

| Instance type | GPU | Hourly price | Tokens per second (runs 1, 2, 3) | First token |
|---|---|---|---|---|
| `L4-1-24G` | NVIDIA L4 | 0.78 EUR | 107.9, 108.0, 107.1 | 0.07 to 0.12 s |
| `L40S-1-48G` | NVIDIA L40S | 1.46 EUR | 254.3, 253.0, 254.1 | 0.04 to 0.10 s |
| `H100-1-80G` | NVIDIA H100 PCIe | 2.86 EUR | 285.3, 289.4, 287.1 | 0.05 to 0.12 s |

Single-request figures, not a load test. Answers were 740 to 1980 tokens.

Defect found and fixed: the first build set the snap to a port chosen in
the manifest, and `smollm3 set http.port=...` never returned (the
documentation says such a change asks for confirmation). The build failed
at that step and cleaned up. For a snap the documentation does not list,
the recipe now reads the port from the installed snap (`backend_port =
"auto"`) and changes nothing. `inference-snap build <snap> --channel beta`
therefore works by name for such a snap too. A port given explicitly in a
manifest for a snap whose own port differs can still hang the same way.

Observation: this snap's own port, 8366, is the one the documentation
reserves for Clef Flash.

Teardown: the three instances were destroyed and verified absent. The
protected snapshot `smollm3-root-v1` (100 GB) was first kept at the
owner's request, then deleted the same day at the owner's request with
`inference-snap destroy --env smollm3 --delete-snapshot`; the provider
confirmed it no longer exists. `fr-par-2` holds no server, volume, IP or
snapshot. `validated_hardware` of the artifact lists `L4-1-24G` only:
validations of later instances are kept on the appliance record and are
not yet added to that list.

Cost of this section, estimated from run times: about 30 minutes of L4,
8 minutes of L40S and 6 minutes of H100, roughly 0.9 EUR.

