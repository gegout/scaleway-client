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
