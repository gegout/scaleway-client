# Installer recipes

Crate: `crates/installers` (`scwc-installers`). Requirements: BUILD-02, BUILD-03, BUILD-04, ART-01, ART-02, SEC-04, SEC-05, INV-5, INV-9, OD-3, OD-4.

**Two recipes were run against live guests:** `script` (12 December 2026, see `docs/progress.md`) and `inference-snap-appliance` version `1-tls-selfsigned` (13 December 2026, see `docs/live-validation.md` section 6). The `inference-snap` and `anbox-cloud-appliance` recipes were not. Every test uses the mock guest. Each step below is either *verified by documentation* (the command or key is quoted from an official page) or *gated* (it returns an error with `gated: true` and runs no guest command). "Verified by documentation" does not mean "tested on a machine".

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

## 2b. Recipe `inference-snap-appliance`, versions `1`, `1-tls-selfsigned` and `1-tls`

Source: `crates/installers/src/inference_appliance.rs`. Tests: `crates/installers/tests/inference_appliance.rs`. One struct, `InferenceAppliance { tls, self_signed }`, registered three times: version `1` serves plain HTTP; version `1-tls-selfsigned` serves HTTPS with a certificate generated on the guest; version `1-tls` serves HTTPS with a certificate supplied by reference. The appliance builder passes `public_port` 80 for version `1` and 443 for the two HTTPS versions. `capture_supported` is `true`. No step is gated.

Version `1-tls-selfsigned` writes a fixed request configuration (`tls-request.cnf`: subject and `subjectAltName` are the address this client reaches the guest at, `basicConstraints = critical,CA:FALSE`, `extendedKeyUsage = serverAuth`) and runs `openssl req -x509 -config ... -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -sha256 -days 825`. The private key is created on the guest and never read. `facts` returns the certificate (`tls_certificate_pem`, read with `cat`) and its SHA-256 fingerprint (`openssl x509 -fingerprint -sha256`). The openssl options come from its manual; they were not run on a guest.

**Versions `1-tls-selfsigned` ran live on 13 December 2026** with the snaps `smollm2` (CPU) and `qwen3-6` (L4 GPU): every step, including capture and restore (`docs/live-validation.md`, section 6). Versions `1` and `1-tls` have run against the fake guest only. The inference snap commands come from the pages of section 1.1 or from the live runs of 12 December 2026 named in the step table. The nginx, ufw, apt, dpkg, findmnt, ss and systemd commands come from their standard manuals; no page was read again for them.

What it builds on the guest:

```
client -> nginx  <listen_address>:<public_port>  (Bearer key, no buffering, long timeouts)
            -> inference snap  127.0.0.1:<backend_port>
       second port of the snap 127.0.0.1:<management_port>  (local only)
```

### 2b.1 Parameters and secrets

| Key | Values | Meaning |
|---|---|---|
| `snap` (required) | `^[a-z0-9][a-z0-9-]{0,39}$` | Snap name. It is also the CLI command name. |
| `channel`, `revision` | as in 2.1 | Passed to `snap install`. |
| `gpu` | `nvidia` (default), `none` | `nvidia`: driver >= 575 is required and the active engine must not be a CPU engine. |
| `nvidia_userspace` | `auto` (default), `skip` | `auto`: install the matching NVIDIA userspace when snapd could not expose the GPU to the snap. |
| `engine` | `auto` (default) or an engine name | A name must appear in `<snap> list-engines`. |
| `model` | model id (letters, digits, `.`, `-`, `_`, `:`) | Optional. The exact id `/models` must list. |
| `backend_port` (required) | 1 to 65535 | The snap's `http.port`, on `127.0.0.1`. |
| `management_port` | 1 to 65535 | The snap's `webui.http.port`, only when the snap lists that key. |
| `public_port` (required) | 1 to 65535 | The port nginx listens on. The three ports must differ. |
| `listen_address` | IPv4, default `0.0.0.0` | Address nginx listens on. |
| `firewall` | `ufw` (default), `none` | `none`: no firewall rule is written or checked. |
| `ssh_port` | default 22 | Allowed before ufw is enabled. The port this client is connected to is allowed as well when it differs. |
| `startup_timeout_secs` | 60 to 7200, default 1200 | Longest wait for the model. Polls are 10 s apart, waited on the guest with `sleep`. |
| `request_timeout_secs` | 60 to 86400, default 3600 | nginx `proxy_read_timeout` and `proxy_send_timeout`. |
| `min_free_disk_gb` | 1 to 9999, default 40 | Project threshold. Not a documented figure. |
| `reselect_engine` | `false` (default), `true` | `true`: `restore_finalize` runs `use-engine --auto --assume-yes`. |

Unknown keys and malformed values are rejected before any guest command, in every step.

Secret references: `api_key` (both versions), `tls_certificate` and `tls_private_key` (version `1-tls`, PEM). The API key must be 16 to 256 characters of `[A-Za-z0-9._~+/=-]`; anything else fails with class `configuration` and the value is not shown. `preflight`, `configure`, `validate` and `restore_finalize` need the key. `install`, `prepare_capture`, `discover_endpoints` and `facts` do not.

### 2b.2 Files on the guest

| Path | Mode | Content |
|---|---|---|
| `/etc/scaleway-client/inference/` | 0700 root | Created with `install -d`. |
| `/etc/scaleway-client/inference/auth.conf` | 0600 | One line `"Bearer <key>" 1;`, or a comment only when the image is sealed. |
| `/etc/scaleway-client/inference/tls.crt`, `tls.key` | 0600 | The HTTPS versions. Uploaded for `1-tls`, generated on the guest for `1-tls-selfsigned`. |
| `/etc/scaleway-client/inference/tls-request.cnf` | 0600 | Version `1-tls-selfsigned` only. No secret. |
| `/etc/nginx/conf.d/scaleway-client-inference.conf` | 0644 | `map $http_authorization $scwc_auth_ok { default 0; include .../auth.conf; }` and one `server`: `listen <listen_address>:<public_port>` (`ssl`, `ssl_certificate`, `ssl_certificate_key` for `1-tls`), `if ($scwc_auth_ok = 0) { return 401; }`, `proxy_pass http://127.0.0.1:<backend_port>`, `proxy_http_version 1.1`, empty `Connection` and `Authorization` headers towards the snap, `proxy_buffering off`, `proxy_cache off`, `proxy_request_buffering off`, both timeouts, `client_max_body_size 32m`. It also sets `map_hash_bucket_size 512` so that a long key fits. |

`/etc/nginx/sites-enabled/default` is removed. Files are written with the guest upload port (content never on a command line). `nginx -t` runs before every restart.

### 2b.3 Steps

"live 12 Dec" means: verified live 12 December 2026 (qwen3-6, gemma3, smollm2 2.0.0), outside this recipe. "manual" means the tool's standard manual.

| Step | Source | Detail |
|---|---|---|
| preflight: OS, architecture, disk, snapd | as in 2.2 | Ubuntu 24.04 or newer; `x86_64` or `aarch64`; `df` on `/`; `snap version`. |
| preflight: weights on the boot volume | manual (findmnt) | `findmnt -n -o SOURCE --target /var/lib/snapd` must equal the same for `/`. |
| preflight: GPU | drivers how-to (>= 575) | `nvidia-smi --query-gpu=name,driver_version --format=csv,noheader`. The GPU name is logged. Skipped with `gpu=none`. |
| install: NVIDIA userspace | live 12 Dec (`catalog/application-qwen36-gpu.toml`) | Only when `gpu=nvidia`, `nvidia_userspace=auto` and `test -e /usr/lib/<arch>-linux-gnu/libnvidia-glcore.so.<version of /sys/module/nvidia/version>` fails. `apt-get update -qq`; `apt-get install -y -qq libnvidia-gl-<major>-server nvidia-headless-<major>-server-open nvidia-compute-utils-<major>-server libnvidia-compute-<major>-server nvidia-utils-<major>-server`; `systemctl stop nvidia-persistenced`; `snap stop <snap>`; `modprobe -r` of `nvidia_uvm`, `nvidia_drm`, `nvidia_modeset`, `nvidia`; `modprobe nvidia`; `modprobe nvidia_uvm`; after the snap is installed `/usr/lib/snapd/snap-discard-ns <snap>` and `snap start <snap>`; then the library test again, which must pass. No reboot. `DEBIAN_FRONTEND=noninteractive` travels through `GuestCommand::env`. The live run used a shell script and x86_64; these argument vectors and the aarch64 path were not run. |
| install: snap | snap manual | The same code as `inference-snap` (2.2). |
| install: nginx, ufw | manual (dpkg-query, apt-get) | `dpkg-query --show --showformat=${db:Status-Status} <package>`; `apt-get install -y nginx [ufw]` only for what is missing. |
| configure 1: discovery | models-cli reference | `<snap> --help`, `<snap> get`, `<snap> list-engines`, `<snap> show-machine`. The command names, keys and engines found are logged. See 2b.4. |
| configure 2: engine | reference for `use-engine`; live 12 Dec for `--assume-yes` | `engine=auto`: `sudo <snap> use-engine --auto --assume-yes` once, only when `status` shows no engine, or a CPU engine with `gpu=nvidia`. A name: `sudo <snap> use-engine <name> --assume-yes` only when it differs from the active engine. Then `status` again. |
| configure 3: ports | configure-snap and openai-api how-tos; parallel-install how-to for `webui.http.port` | `<snap> get <key>`, `sudo <snap> set <key>=<value>` for `http.port=<backend_port>`, `http.host=127.0.0.1` and, when listed, `webui.http.port=<management_port>`; `sudo snap restart <snap>` when something changed; `get` again. If `status` then shows an API path other than `/v1` the step fails: `http.base-path` is not changed. |
| configure 4: model | live 12 Dec for `use-model --assume-yes` | Only with `model`. `curl http://127.0.0.1:<backend_port>/v1/models` is polled until a model is listed. If the wanted id is missing: `sudo <snap> use-model <model> --assume-yes`, then polled again. Without a discovered `use-model` the step fails and names the model served. |
| configure 5: proxy | manual (nginx) | Directory, `auth.conf`, TLS files, nginx configuration, `rm -f` of the default site, `nginx -t`. |
| configure 6: firewall | manual (ufw) | `ufw allow <ssh_port>/tcp` first, `ufw allow <public_port>/tcp`, `ufw --force enable`. The backend and management ports are never allowed. |
| configure 7: services | snap manual, manual (systemctl) | `snap start --enable <snap>`, `systemctl enable nginx`, `systemctl restart nginx`. |
| validate | see 2b.5 | Twelve checks. |
| prepare_capture | manual; cloud-init reference | Placeholder `auth.conf`; `rm -f tls.crt tls.key`; `cat auth.conf` must show no `Bearer` (else class `health`, nothing else runs); `snap stop <snap>` (not `--disable`); `systemctl stop nginx` (stays enabled); `cloud-init clean --logs --machine-id`; `sync`. The log says the snapshot holds no API key. |
| restore_finalize | as configure 5 to 7 | Key and TLS files again, `nginx -t`, services, ufw rules. With `reselect_engine=true`: `use-engine --auto --assume-yes`, under the rule of 2b.4. |
| discover_endpoints | none | No guest command. One endpoint `openai`: `http` (`https` for `1-tls`), `public_port`, base path `/v1`. |
| facts | manual; fixed probe | See 2b.6. |

Every step can be run again. `configure` and `restore_finalize` always rewrite the proxy files and restart nginx, so they always report a change.

### 2b.4 What is discovered at run time

The models-cli reference does not document `use-model` or `--assume-yes` for `use-engine`. Their presence is read from the snap itself:

- a command is used only when `<snap> --help` lists it (first word of an indented line);
- `use-engine` and `use-model` run only when `<snap> <command> --help` shows `--assume-yes`;
- `webui.http.port` is set only when `<snap> get` lists that key; otherwise the log says the snap exposes no second port key;
- a named engine must be in the output of `<snap> list-engines`.

When a needed command or flag is absent the step fails with class `contract` and names what is missing. Nothing is guessed, and no command that could prompt is run. The layout of these help texts and tables is not documented: the parser reads first words only, and a snap that prints another layout gets this explicit failure.

### 2b.5 Health checks

Always these twelve, in this order. A check that cannot run is present and failed.

| Check | Passes when |
|---|---|
| `gpu` | `gpu=nvidia`: `nvidia-smi` reports a GPU and the active engine is not a CPU engine. `gpu=none`: always, detail "not required". |
| `engine` | `status` reports an engine. |
| `model_local` | `snap changes` shows no `Doing`, `Do` or `Undoing` row and `status` reports a model. |
| `weights_on_boot_volume` | The `findmnt` comparison of preflight, and `ls -1 /var/lib/snapd/snaps` lists a `<snap>_*` or `<snap>+*` file. |
| `service` | `services.server` is `active` and `systemctl is-active nginx` says `active`. |
| `ports_local_only` | From `ss -Hltn`: the backend port listens, and only on `127.0.0.0/8` or `[::1]`; the management port, if it listens, likewise; the public port listens. |
| `firewall` | `ufw status` is active, allows the public port, and allows neither local port. `firewall=none`: always, detail "not managed". |
| `unauthorized_rejected` | `curl --output /dev/null --write-out %{http_code} <url>/models` answers 401 without a key and 401 with a wrong key. |
| `models` | With the key, `/models` lists a model (the exact `model` when given), polled within `startup_timeout_secs`. |
| `inference` | With the key, a chat completion returns at least one choice. |
| `streaming` | With the key, `"stream": true` and `curl --no-buffer`: at least two `data:` lines and `data: [DONE]`. |
| `autostart_enabled` | `systemctl is-enabled nginx` says `enabled` and `snap services <snap>` shows the server `enabled`. |

Requests go to the guest's own address (`127.0.0.1`, or `listen_address` when it is not `0.0.0.0`). For `1-tls` they use `--insecure`, because the certificate names the public host; this is done towards the guest's own address only. A CPU engine is recognised by a `cpu` part in its name: engine names are not listed in the documentation.

### 2b.6 Facts

`facts` returns: `os`, `os_version`, `kernel`, `architecture`, `gpu_name`, `nvidia_driver` (both absent with `gpu=none`), `snap`, `snap_version`, `snap_revision`, `snap_channel`, `engine`, `model`, `weights_fingerprint`, `model_checksum`, `boot_id`.

`weights_fingerprint` is the SHA-256 of the sorted "name size" listing of the `<snap>_*` and `<snap>+*` regular files in `/var/lib/snapd/snaps`. `model_checksum` is the SHA-256 of the largest of them; it is absent when the file cannot be read. Both come from one fixed `python3` program sent on standard input (`WEIGHTS_PROBE`), run with sudo; its only argument is the snap name. The file names of model components are not documented, which is why every file of the snap is counted. Values are guest data: at most 128 characters, and any character outside letters, digits and ` ._-:/+` becomes `_`.

### 2b.7 Security model

- The snap listens on `127.0.0.1` only. The only public listener is nginx, and it answers 401 unless the `Authorization` header is exactly `Bearer <key>`. The header is not forwarded to the snap.
- The key is in no argument vector, log, note, error message or check detail. It reaches the guest as an uploaded file of mode 0600 in a root-only directory. For the health checks, `curl` reads the header from `--config -` on standard input.
- **The key is not in the snapshot.** `prepare_capture` replaces `auth.conf` with a placeholder and deletes the TLS files before anything else, and reads the file back. A restored instance answers 401 to every request (the HTTPS versions: nginx does not start, because the certificate was removed too) until `restore_finalize` injects the key of that deployment. Two deployments of one snapshot can have different keys.
- Version `1` sends the key in clear text over the network. Use it on a private network or behind a TLS terminator; otherwise use an HTTPS version.
- The key is generated by the client, never chosen by the operator: one per build runtime, a new one per deployment.
- The firewall allows SSH and the public port only. SSH is allowed before the firewall is enabled.

### 2b.8 Not verified

- Any step on a live guest, including the argument-vector form of the NVIDIA userspace fix and its aarch64 library path.
- The layout of `<snap> --help`, `<snap> get` and `<snap> list-engines` (see 2b.4), and the columns of `snap changes`, `snap services`, `ss` and `ufw status` as the parsers read them.
- That `use-engine` and `use-model` restart the server by themselves.
- That every engine without GPU acceleration has `cpu` in its name.
- snapd's own device identity is not changed by `prepare_capture`, as for `inference-snap`.
- The openssl invocation of `1-tls-selfsigned`, and that the client's TLS library accepts the generated end-entity certificate as its own trust anchor for an IP address.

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
3. **Inference snap, remote access.** Use the `inference-snap-appliance` recipe (section 2b): it keeps the API on `127.0.0.1` and puts an authenticated proxy in front of it. Do not set `http_host` to a public address.
4. **Inference snap, GPU driver.** Use a base image that already has NVIDIA driver 575 or newer, or set `gpu=none` for a CPU-only build.
5. **Anbox, node preparation.** On a test guest, run `anbox-cloud-appliance prepare-node-script`, review the output, and store the reviewed script as a supplied recipe for that appliance version. Apply it (or bake it into the base image), reboot if it asks to, then set `node_prepared=yes`.
6. **Anbox, capture and restore.** Do not capture an initialized appliance. Run the install recipe on each new guest. To lift the gate, get a written statement from Canonical that covers cloning on your platform, the Ubuntu Pro entitlement of clones, and identity handling, then add a new recipe version.
7. **Anbox, dashboard.** After the build, run `sudo anbox-cloud-appliance dashboard register <email>` by hand and open the link within one hour.
8. **Before trusting any recipe**, run it once on a live guest and compare each step with this page. Update the tables when a step is confirmed or disproved.
