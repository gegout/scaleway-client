# Installer recipes

Crate: `crates/installers` (`scwc-installers`). Requirements: BUILD-02, BUILD-03, BUILD-04, ART-01, ART-02, SEC-04, SEC-05, INV-5, INV-9, OD-3, OD-4.

**Only the `script` recipe was run against a live guest** (12 December 2026, see `docs/progress.md`). The `inference-snap` and `anbox-cloud-appliance` recipes were not. Every test uses the mock guest. Each step below is either *verified by documentation* (the command or key is quoted from an official page) or *gated* (it returns an error with `gated: true` and runs no guest command). "Verified by documentation" does not mean "tested on a machine".

All pages were read on 2026-12-12.

## 1. Sources consulted

### 1.1 Inference snaps

| URL | What was confirmed |
|---|---|
| https://github.com/canonical/inference-snap-maker-sdk | A toolkit for *building* inference snaps (`workshop launch`, `opencode --auto`). It documents no runtime command, engine or configuration key. Nothing in the recipe comes from it. |
| https://documentation.ubuntu.com/inference-snaps/ | Index of the official documentation. The pages below are linked from it. |
| https://documentation.ubuntu.com/inference-snaps/tutorial/getting-started/ | Requirement: "A computer running an operating system that supports snaps, e.g., Ubuntu 24.04 LTS. Older Ubuntu versions aren't supported." Install: `sudo snap install gemma4`. "During installation, the snap detects information about your system ... to select an appropriate engine". "the server used for inference with the model starts automatically". Status command and its output (below). Local API: `http://127.0.0.1:8336/v1`, `curl --silent --show-error http://127.0.0.1:8336/v1/chat/completions --data '{ "max_tokens": 300, "messages": [...] }'`. |
| https://documentation.ubuntu.com/inference-snaps/reference/models-cli/ | "The CLI interface is the same across all inference snaps." Syntax `<inference-snap> [COMMAND] [OPTIONS] [ARGS]`. Commands: `status`, `chat`, `get [key]`, `set <key>=<value>` ("Unknown keys are rejected."), `list-engines`, `show-engine <engine>`, `use-engine <engine>`, `use-engine --auto`, `show-machine`, `prune-cache`. "Switching engines will trigger the download of engine resources (as snap components). A confirmation prompt will appear before downloading." `--assume-yes` is documented for `prune-cache` only. Service management: `snap logs|start|stop|restart <snap>`. |
| https://documentation.ubuntu.com/inference-snaps/how-to/usage/configure-snap/ | `<inference-snap> get`, `<inference-snap> get <key>`, `sudo <inference-snap> set <key>=<new-value>`, then `sudo snap restart <inference-snap>`. Keys shown in examples: `http.host`, `http.port`, `http.base-path`, `verbose`. "The available configurations depend on the active engine." |
| https://documentation.ubuntu.com/inference-snaps/how-to/usage/openai-api/ | "The OpenAI API URL is reported by the status command". "The URL is in the format `http://localhost:<port>/<base-path>`". `<inference-snap> set http.port=9090`, `<inference-snap> set http.host=0.0.0.0`. `curl <api-url>/models` ("the `id` field containing the model name"). `curl <api-url>/chat/completions -H "Content-Type: application/json" -d '{"model": "<model-name>", "messages": [{"role": "user", "content": "Hi there!"}], "temperature": 0.7}'`. "If the client requires an API key, leave this blank or enter a placeholder value." No authentication is described. |
| https://documentation.ubuntu.com/inference-snaps/how-to/usage/manage-snap-services/ | `sudo snap stop --disable <inference-snap>`, `sudo snap start <inference-snap>`, `sudo snap restart <inference-snap>`, `sudo snap logs <inference-snap>`. |
| https://documentation.ubuntu.com/inference-snaps/how-to/usage/switch-between-engines/ | `<inference-snap> engines`, `sudo <inference-snap> use-engine <engine-name>`, then `<inference-snap> status`. COMPAT values `yes`, `exptl`, `no`. |
| https://documentation.ubuntu.com/inference-snaps/how-to/usage/parallel-install/ | `sudo gemma4_12b set http.port=8436 webui.http.port=8437` ("When prompted, confirm the restart."), `gemma4_12b models`, `sudo gemma4_12b use-model gemma4-12b` ("Confirm the prompt to restart the instance."). These commands prompt. No non-interactive option is documented for them. |
| https://documentation.ubuntu.com/inference-snaps/how-to/setup/drivers/ | "Inference snaps use CUDA Toolkit 12.9, so they need NVIDIA driver version 575 or higher". Check: `apt list --installed nvidia-driver*`. Install: `sudo apt install nvidia-driver-xxx`, `sudo reboot`, then `sudo <inference-snap> use-engine --auto`. |
| https://documentation.ubuntu.com/inference-snaps/explanations/engine-auto-selection/ | The engine is selected at install or with `use-engine --auto`. "Experimental engines are excluded from automatic selection." |
| https://documentation.ubuntu.com/inference-snaps/reference/snaps/ | Snaps are published for `amd64` and `arm64`. |
| https://documentation.ubuntu.com/inference-snaps/reference/network-ports/ | Each snap has a registered TCP port (range starts at 8323). The recipe does not hard-code a port. It reads the URL from `status`. |
| https://manpages.ubuntu.com/manpages/noble/en/man8/snap.8.html | `snap install` options `--channel` ("Use this channel instead of stable") and `--revision` ("Install the given revision of a snap"). `snap refresh --revision` ("Refresh to the given revision"). `snap list`. `snap start --enable`, `snap stop --disable`. |
| https://cloudinit.readthedocs.io/en/latest/reference/cli.html | `cloud-init clean --logs --machine-id`: "Set /etc/machine-id to uninitialized ... Best practice when cloning a golden image, to ensure the next boot of that image auto-generates a unique machine ID." |

Documented `status` output (tutorial), the only shape the recipe parses:

```
engine: nvidia-gpu
services:
    server: active
    server-webui: active
entrypoints:
    openai:
        url: http://127.0.0.1:8336/v1
    webui:
        url: http://127.0.0.1:8337
model:
    name: gemma4-e4b
```

Not found in the documentation, so UNVERIFIED and not used:

- any snap interface to connect by hand (for example `hardware-observe`);
- a disk space requirement (the 20 GiB default is a project choice, see 2.1);
- authentication, API keys or an authenticated proxy for the API;
- a non-interactive form of `use-engine`, `use-model` or of the restart prompt of `set`;
- a machine-readable (`--format=json`) form of `status`;
- any statement on snapshots or cloning of a guest with an inference snap.

`snapcraft.io/docs` pages were fetched but gave no usable text for `--revision`. The Ubuntu manual page for `snap` was used instead.

### 1.2 Anbox Cloud appliance

| URL | What was confirmed |
|---|---|
| https://canonical.com/anbox-cloud/docs/tutorial/installing-appliance/ | Steps, in order: `sudo pro attach $token`; `sudo pro enable anbox-cloud` ("installs the anbox-cloud-appliance snap from the latest/stable track and configures the necessary apt repositories"); `anbox-cloud-appliance prepare-node-script` then `anbox-cloud-appliance prepare-node-script \| sudo bash -ex` (installs `linux-modules-extra` for the binder driver and, if a GPU is present, GPU drivers); `sudo anbox-cloud-appliance init` (interactive; the tutorial answers Yes to "Do you want to setup access to the AMS API for your current user"); `sudo anbox-cloud-appliance dashboard register your_email@email.com`; dashboard at `https://<machine-address>`. "The Ubuntu Pro (Infra-only) token does not work". "installing the appliance will take over the entire instance". |
| https://canonical.com/anbox-cloud/docs/reference/requirements/ | Appliance: "Ubuntu 22.04 LTS (Jammy Jellyfish)", "Ubuntu 24.04 LTS (Noble Numbat)"; server or cloud variant only; "64 bit x86 or Arm CPU with >= 4 CPU cores", "8 GB of memory", "30 GB of free disk space on the main disk"; "Images with virtualized Android ... the host CPU must support hardware virtualisation and /dev/kvm must be available"; LXD >= 5.21. |
| https://canonical.com/anbox-cloud/docs/reference/cmd-ref/appliance/anbox-cloud-appliance_init/ | Flags: `--auto` "Automatic (non-interactive) mode", `--force`, `--preseed` "Pre-seed mode, expects YAML config from stdin". |
| https://canonical.com/anbox-cloud/docs/reference/cmd-ref/appliance/anbox-cloud-appliance_status/ | `anbox-cloud-appliance status [flags]`, `--format string` "Output format (yaml\|json)". No output example and no field list. |
| https://github.com/canonical/anbox-cloud-docs (commit 92b8d90, 2026-12-08) | Source of the pages above. `reference/appliance-preseed.md` documents the preseed keys (`network.listen-address`, `lxd.storage-pool`, `ams.api.allowed-uids`, ...). Release note 1.23.0: status "now displays the initialization status of the appliance and its version". |
| https://canonical.com/anbox-cloud/docs/howto/install-appliance/ | "Supported cloud platforms": AWS, Azure, Google Cloud. Scaleway is not named. |
| https://canonical.com/anbox-cloud/docs/reference/supported-rendering-resources/ | GPU is optional. NVIDIA, Intel and AMD are supported. Software rendering is used "if no GPU is detected". |
| https://documentation.ubuntu.com/pro-client/en/latest/howtoguides/how_to_attach_with_config_file/ | `sudo pro attach --attach-config /path/to/file.yaml`. "When using --attach-config the token must be passed in the file rather than on the command line. This is useful in situations where it is preferred to keep the secret token in a file." File content: `token: YOUR_TOKEN_HERE`. |
| https://documentation.ubuntu.com/pro-client/en/latest/references/commands/ | `pro attach [-h] [--no-auto-enable] [--attach-config ATTACH_CONFIG] [--format {cli,json}] [token]`; exit codes "0: on successful attach, 1: in case of any error while trying to attach, 2: if the machine is already attached". `pro enable [-h] [--access-only] [--assume-yes] ...`. `pro status [-h] [--wait] [--format {tabular,json,yaml}] [--simulate-with-token TOKEN] [--all]`; columns SERVICE, ENTITLED ("yes or no"), STATUS. |
| https://documentation.ubuntu.com/pro-client/en/latest/references/api/ | `pro api u.pro.status.is_attached.v1` (attribute `is_attached`), `pro api u.pro.status.enabled_services.v1` (attribute `enabled_services[].name`). Envelope: `{"data": {"attributes": {...}}, "result": "<success\|failure>"}`. |
| https://documentation.ubuntu.com/pro-client/en/latest/howtoguides/enable_anbox/ | `sudo pro enable anbox-cloud` and its expected output. |
| https://documentation.ubuntu.com/pro-client/en/latest/howtoguides/how_to_migrate_attached_machines/ and `.../create_pro_golden_image/` | A clone of an attached VM "inherits the attachment" and counts as another machine. A golden image "should not" be left attached. The golden image guide covers Ubuntu Pro cloud images only. Neither page covers an initialized Anbox Cloud appliance. |

Could not be read:

- `https://canonical-anbox-cloud-docs.readthedocs-hosted.com/reference/requirements/` (the link target in the tutorial) asks for a login. The same page was read at `canonical.com/anbox-cloud/docs/reference/requirements/`.
- The Anbox Cloud "Network ports" page was not read. The recipe opens no firewall rule and reports only the dashboard address from the tutorial.

Not found, so UNVERIFIED:

- the JSON field names of `pro status --format json` (the recipe reads `services[].name` and `services[].entitled`, which mirror the documented columns; if they are absent, the entitlement is "unknown" and the step fails);
- the fields of `anbox-cloud-appliance status`;
- any supported procedure to capture, clone or restore an initialized appliance;
- any statement that Scaleway is a supported or certified platform.

## 2. Recipe `inference-snap`, version `1`

For builds from a base image only. Software in an existing snapshot is never reinstalled.

### 2.1 Parameters

| Key | Values | Meaning |
|---|---|---|
| `snap` (required) | `^[a-z0-9][a-z0-9-]{0,39}$` | Snap name. It is also the CLI command name. |
| `channel` | `stable`, `latest/stable`, `track/risk/branch` | Passed as `--channel=<v>`. |
| `revision` | `^[1-9][0-9]{0,8}$` | Passed as `--revision=<v>`. |
| `gpu` | `nvidia` (default), `none` | `nvidia`: preflight requires `nvidia-smi` and driver >= 575. `none`: no GPU probe. |
| `min_free_disk_gb` | 1 to 9999, default 20 | Project threshold. Not a documented figure. |
| `http_port` | 1 to 65535 | Documented key `http.port`. |
| `http_host` | IPv4 address | Documented key `http.host`. Only `127.0.0.1` is applied. Any other value is gated. |
| `engine`, `model`, `auth_proxy` | short word | Known keys that are always gated (see below). |

Unknown keys and malformed values are rejected before any guest command.

### 2.2 Steps

| Step | Status | Detail |
|---|---|---|
| preflight: OS | verified by documentation | `cat /etc/os-release`; Ubuntu 24.04 or newer. |
| preflight: architecture | verified by documentation | `uname -m`; `x86_64` or `aarch64`. |
| preflight: disk | project threshold | `df --output=avail -B1 /`. The documentation gives no figure. |
| preflight: snapd | verified by documentation | `snap version`; exit 127 fails. |
| preflight: GPU | verified by documentation (driver >= 575) | `nvidia-smi --query-gpu=name,driver_version --format=csv,noheader`. The inference snaps pages use `apt list`; `nvidia-smi` is the NVIDIA tool. Missing tool or unreadable output is "unknown" and fails. |
| preflight: driver installation | not automated | `apt install nvidia-driver-xxx` and a reboot are documented. The recipe does not do it. Put the driver in the base image. |
| install | verified by documentation | `snap list <snap>`; if absent `sudo snap install <snap> [--channel=..] [--revision=..]`; if the revision differs `sudo snap refresh <snap> --revision=..`; then `snap list` again. A second run installs nothing. An existing install on another channel is an error, not a silent switch. |
| configure: nothing requested | verified by documentation | No command. The engine chosen at install is kept. The log says so. |
| configure: `http_port`, `http_host=127.0.0.1` | verified by documentation | `<snap> get <key>`; `sudo <snap> set <key>=<value>`; `sudo snap restart <snap>`; `<snap> get <key>` again. One how-to says `set` may ask to confirm a restart. If it does, the command gets no answer and the step fails within its deadline. |
| configure: `engine` | **gated** `configure.engine` | `use-engine` asks for confirmation. No non-interactive option is documented. |
| configure: `model` | **gated** `configure.model` | `use-model` appears in one how-to, with a prompt. |
| configure: `auth_proxy` | **gated** `configure.auth_proxy` | No authentication or proxy is documented. No key is invented. |
| configure: `http_host` not loopback | **gated** `configure.http_host_non_loopback` | Documented, but it would expose an unauthenticated API. |
| validate: service | verified by documentation | `<snap> status`; `services.server` must be `active`. The engine name is recorded, not judged. |
| validate: local request | verified by documentation | Only if `status` reports a plain `http://127.0.0.1` or `http://localhost` URL. `curl <url>/models` gives the model ID. `curl <url>/chat/completions` must return a `choices` array. Model ID and endpoint are in the check details. Any other URL is not contacted and the report is unhealthy. |
| prepare_capture | verified by documentation | `sudo snap stop --disable <snap>`; `sudo cloud-init clean --logs --machine-id`; `sync`. snapd's own device identity is not changed: no supported procedure was found. The log says so. |
| restore_finalize | verified by documentation | `sudo snap start --enable <snap>`. |
| restore_finalize: engine re-selection | **gated** `restore_finalize.engine_reselect` (skipped, logged) | `use-engine --auto` is documented for new hardware but prompts. Restore on the same hardware type. |
| discover_endpoints | verified by documentation | The `openai` URL from `status`. It is a loopback address. Nothing is exposed by the recipe. |

## 3. Recipe `anbox-cloud-appliance`, version `1`

`capture_supported` is `false`. Scaleway is not named as a supported or certified platform. The recipe does not assume it is. The appliance takes over the whole guest: use a dedicated guest.

### 3.1 Parameters and secret

| Key | Values | Meaning |
|---|---|---|
| `gpu` | `none` (default), `nvidia` | `nvidia`: `lspci` must list an NVIDIA display device. |
| `require_kvm` | `false` (default), `true` | `true`: `/dev/kvm` must exist (virtualized Android images). |
| `node_prepared` | `no` (default), `yes` | `yes`: the operator states that the reviewed prepare-node script was applied. |

Secret reference: `ubuntu_pro_token`. It must be 16 to 128 letters and digits.

How the token reaches the guest: the documented `--attach-config` file. The recipe creates `/run/scwc-pro-attach.yaml` (tmpfs, owner root, mode 0600) with `install`, writes `token: <value>` into it through the standard input of `dd`, runs `sudo pro attach --attach-config <file>`, then removes the file, also when the attach fails. The token is never in an argument vector and never in a log. Trade-off: the token is on the guest's tmpfs for the duration of the attach. The alternative in the tutorial, `pro attach $token`, shows the token in the process list and is not used.

### 3.2 Steps

| Step | Status | Detail |
|---|---|---|
| preflight: OS | verified by documentation | Ubuntu 22.04 or 24.04. The desktop variant is unsupported but cannot be detected reliably; it is not checked. |
| preflight: architecture, CPU, memory, disk | verified by documentation | `uname -m`, `nproc` (>= 4), `/proc/meminfo` (>= 7 500 000 kB, for "8 GB"), `df` (>= 30 GiB on `/`). |
| preflight: virtualization | verified by documentation | `test -e /dev/kvm`. Reported. Fatal only with `require_kvm=true`. |
| preflight: kernel (binder) | not checked | The module comes from the gated prepare-node step. |
| preflight: GPU | verified by documentation (optional) | `lspci` only with `gpu=nvidia`. Missing tool is "unknown" and fails. |
| preflight: Ubuntu Pro | verified by documentation / partly unverified | `pro api u.pro.status.is_attached.v1`. If attached: `pro status --all --format json` and `entitled` must be `yes` (field names unverified; unknown fails). If not attached: the secret must be present; the entitlement is checked right after attach. |
| install: attach | verified by documentation | Skipped when already attached. Exit code 2 ("already attached") is accepted. |
| install: enable | verified by documentation | `pro api u.pro.status.enabled_services.v1`; if absent `sudo pro enable anbox-cloud --assume-yes`; verified again; `snap list anbox-cloud-appliance`. |
| configure: prepare node | **gated** `configure.prepare_node` | The tutorial pipes a script generated on the guest into `sudo bash -ex`. The recipe never executes guest output and never uses a shell. Without `node_prepared=yes`, configure returns the gate and runs nothing. |
| configure: init | verified by documentation, with a difference | `sudo anbox-cloud-appliance init --auto`, once, recorded by the marker `/var/lib/scwc-installers/anbox-cloud-appliance.init-done`. `--auto` keeps every default. The tutorial answers Yes to the AMS API question; `--auto` does not. The `amc` command line path for the login user is therefore not set up. |
| configure: dashboard registration | not automated | `dashboard register <email>` needs a person to open a link. |
| validate | verified by documentation, limited | `snap list anbox-cloud-appliance`; `anbox-cloud` enabled; `sudo anbox-cloud-appliance status --format json` exits 0 with a JSON object. The fields are not documented and are not interpreted. The check detail says so. This proves less than "the appliance works". |
| prepare_capture | **gated** `prepare_capture` | Cloning an attached, initialized appliance is not verified as supported (entitlement, certificates, machine identity). OD-3. |
| restore_finalize | **gated** `restore_finalize` | Same reason. |
| discover_endpoints | verified by documentation | Dashboard: HTTPS, port 443, path `/`. |

## 3b. Recipe `script`, version `1`

Runs the operator's own script on the guest. It is the generic way to
install any application. Source: `crates/installers/src/script.rs`. It is
the only recipe that was run against a live guest (12 December 2026, see
`docs/progress.md`).

| Parameter | Meaning | Default |
|---|---|---|
| `script` | Local path of the install script. Required | none |
| `validate` | Local path of a script whose exit code 0 means healthy | none |
| `timeout_secs` | Longest run of one script, 10 to 86400 | `3600` |
| `sudo` | `true` runs the scripts with `sudo -n` | `true` |

Steps: preflight checks the local files, `bash` and (if asked) `sudo` on the
guest; install uploads the script on standard input to
`/var/lib/scaleway-client/install.sh` and runs it with `bash`; validate runs
the `validate` script and reports its exit code; capture preparation runs
`sync`. A non-zero exit fails the step. The script must be safe to run
twice. Whether a snapshot of the result works on another instance depends on
what the script installs.

```toml
[installer]
recipe = "script"
version = "1"

[installer.params]
script = "/home/me/app/install.sh"
validate = "/home/me/app/validate.sh"

[ssh]
user = "root"
key_ref = "/home/me/.ssh/id_ed25519"
```

The image must accept the SSH key. On Scaleway images this means the public
key is registered in the project's IAM SSH keys before the instance boots.

## 3c. Live findings, 12 December 2026

- **`inference-snap` on Scaleway GPU images.** With `ubuntu_noble_gpu_os_12`
  on an L4 the snap installs, but `nvidia-smi` inside the snap fails
  (exit 12) and the snap sees 0 MiB of VRAM, so no model is selected and
  `validate` fails. The image has a compute-only driver; snapd exposes the
  host driver to snaps only when `libnvidia-glcore.so.<module version>`
  exists. The recipe's preflight runs `nvidia-smi` on the host, which works,
  so it does not catch this. Use an image with the full driver, or the CPU
  variant.
- **Engine and model selection.** `gemma3` 2.0.0 documents `--assume-yes`
  for `use-engine` and `use-model` in its own help. The recipe's `engine`
  and `model` gates were not lifted; a declarative application step can run
  these commands (`catalog/application-inference-gemma-cpu.toml`, run
  live).
- **Readiness.** `validate` now polls `/models` (60 attempts, 10 s apart)
  because the server answers before a model is loaded.
- **`anbox-cloud-appliance`.** Ran live through preflight, attach,
  entitlement, enable and snap install, then stopped at the
  `configure.prepare_node` gate. The entitlement and `pro api` reads now go
  through fixed probe programs sent on standard input, because the raw JSON
  line is longer than the bound on guest output. They need `python3` on the
  guest. The field names `services[].name` and `entitled` were confirmed.

## 4. Rules that hold for every recipe

- Guest commands are argument vectors. There is no shell string and no `sh -c`.
- Parameters are typed. Unknown keys and malformed values stop the step before any guest command.
- Guest output is data. The code reads named fields only. A URL from the guest is contacted only if it is a plain loopback HTTP URL.
- Logs and error messages are redacted with the known secret values, sanitized, and bounded (40 lines, 400 characters each).
- A gated step returns `gated: true`, class `contract`, and runs nothing. It never reports success.
- An unknown prerequisite (unreadable output, missing tool) fails. It is not guessed.

## 5. Operator guidance

How to complete a gated step:

1. **Read the gate.** The error names the step and the reason. `descriptor().gated_steps` lists all of them.
2. **Inference snap, engine or model.** Leave `engine` and `model` unset. The snap selects the engine at install. If you need another one, supply a reviewed recipe that runs the documented command with a tested non-interactive form, and record the snap revision it was tested with.
3. **Inference snap, remote access.** Keep the API on `127.0.0.1`. Put your own reviewed, authenticated TLS proxy in front of it by a supplied recipe. Do not set `http_host` to a public address.
4. **Inference snap, GPU driver.** Use a base image that already has NVIDIA driver 575 or newer, or set `gpu=none` for a CPU-only build.
5. **Anbox, node preparation.** On a test guest, run `anbox-cloud-appliance prepare-node-script`, review the output, and store the reviewed script as a supplied recipe for that appliance version. Apply it (or bake it into the base image), reboot if it asks to, then set `node_prepared=yes`.
6. **Anbox, capture and restore.** Do not capture an initialized appliance. Run the install recipe on each new guest. To lift the gate, get a written statement from Canonical that covers cloning on your platform, the Ubuntu Pro entitlement of clones, and identity handling, then add a new recipe version.
7. **Anbox, dashboard.** After the build, run `sudo anbox-cloud-appliance dashboard register <email>` by hand and open the link within one hour.
8. **Before trusting any recipe**, run it once on a live guest and compare each step with this page. Update the tables when a step is confirmed or disproved.
