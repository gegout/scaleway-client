# `scaleway-client anbox`: an on-demand ARM64 Android test environment

One command runs an APK on real ARM64 Android in the cloud and gives you a
browser link to see and touch it:

```
scaleway-client anbox run my-app.apk
```

The environment is an [Anbox Cloud Appliance](https://canonical.com/anbox-cloud/docs/)
on a Scaleway ARM instance, with a device profile that approximates a
Samsung Galaxy S22 Ultra (SM-S908B/DS). It is an approximation: see
[What it is not](#what-it-is-not).

## What you need

- A working `scaleway-client` profile (`scaleway-client discover` succeeds).
- An Ubuntu Pro token in the secrets file, as `ubuntu_pro_token`. The free
  personal subscription is enough. The client reads it by reference
  (`file:ubuntu_pro_token`); it is never printed, logged or stored on the
  snapshot.
- An SSH key registered in the Scaleway project.

## Commands

| Command | What it does | Bills |
|---|---|---|
| `anbox prepare [--dry-run]` | Builds the appliance once and proves its snapshot by a restore | yes |
| `anbox run <apk>... [--keep-state] [--open]` | Restores or reuses the appliance, installs the APK, launches Android, prints a link | yes |
| `anbox status` | Artifact, runtime, Android instance, estimated cost so far, shutdown time | no |
| `anbox open [--browser]` | A new browser link | no |
| `anbox logs [--package P]` | Logcat of the app of the last run | no |
| `anbox adb -- <args>` | One adb command, for example `anbox adb -- shell pm list packages` | no |
| `anbox screenshot [--output F]` | Screenshot, downloaded as PNG | no |
| `anbox stop` | Destroys the running appliance; the snapshot is kept | stops billing compute |
| `anbox destroy [--delete-artifact]` | Destroys every runtime; with the flag also the snapshot, permanently | stops all billing |
| `anbox profile [--from-adb]` | Shows the device profile, or reads one from a phone on local adb | no |

`run`, `prepare`: `--zone` and `--type` (both repeatable, ordered),
`--ssh-key`, `--config`. Every command accepts `--json`.

Agents use the same use cases through five MCP tools: `anbox_status`,
`anbox_prepare`, `anbox_run`, `anbox_session` (link, logs, screenshot, adb)
and `anbox_destroy`.

## What `run` does

1. Checks the APK locally before anything is rented: it must be an APK, a
   set of split APKs, or an `.apks`/`.xapk` container, and its native code
   must include an ARM ABI. An x86-only APK is refused here.
2. Finds the appliance. A running one is reused. Otherwise it is restored
   from the snapshot. If no proven snapshot exists, the appliance is
   prepared first (about 7 minutes more).
3. Uploads the APK and inspects it on the appliance with `aapt`: package,
   version, Android version required, ABIs, hardware features, Google Play
   services. Problems stop the run; warnings are reported.
4. Creates or updates the Anbox application `apk-<package>` and launches an
   Android instance with the device profile. `--keep-state` instead keeps
   the Android instance and its data and replaces the APK in it.
5. Waits until Android has booted, the app has started and the streaming
   session exists.
6. Prints the browser link.

## The browser link

The link opens a small page served by the appliance, which uses the
official Anbox Streaming SDK to join the streaming session of the Android
instance over WebRTC. Session and token are in the URL fragment, which a
browser does not send to the server.

- The link is a secret that expires (`link_minutes`, default 120). Anyone
  who has it can use the Android instance until then. `anbox open` makes a
  new one.
- The client hands the link to whoever asked and stores it nowhere: not in
  the state database, the journal, the audit trail, a log or a stored
  operation result.
- The certificate is self-signed for the public IP address, so the browser
  shows a warning once. The link result includes the certificate's SHA-256
  fingerprint to compare.

## The device profile

`anbox-cloud-s22-ultra`, the default:

| | Reference device | This environment |
|---|---|---|
| Architecture | arm64-v8a (Exynos 2200) | arm64-v8a, plus 32-bit ARM ABIs, on Ampere or similar server cores |
| Display | 1440 x 3088, density 600 | the same; 1080 x 2316 at density 450 (the phone's FHD+ setting) is lighter and configurable |
| Frame rate | up to 120 Hz | 30 fps stream, configurable up to 60 |
| Android | 16 (One UI) | 15 (AOSP), the newest image Anbox runs in a container on ARM64 |
| Resources | 8 to 12 GB RAM | 4 vCPUs, 8 GB RAM, 16 GB storage, configurable |

Change it in `~/.config/scaleway-client/anbox.toml` (example:
`config/anbox.example.toml`). `scaleway-client anbox profile --from-adb`
reads `getprop`, `wm size` and `wm density` from a phone connected to your
computer and prints the `[profile]` table to paste there.

### What it is not

The environment never claims to be the Samsung device. Nothing is spoofed.
Every `run` result lists what is unavailable:

- Samsung One UI and Samsung system apps: this is stock Android.
- The Exynos GPU: rendering and video encoding are software. Games and
  heavy graphics are slow.
- Google Play services and the Play Store. An APK that uses them is
  reported with a warning and usually fails at the point it needs them.
- Hardware attestation, Knox, StrongBox.
- Camera, microphone, GPS, NFC, Bluetooth, fingerprint reader, S Pen,
  motion sensors, telephony.
- Android 16 and 17 images exist in Anbox only for virtual machines, which
  need KVM; Scaleway ARM instances do not offer it.

## The reusable appliance

`anbox prepare` (or the first `run`) does this once:

1. Discovers the ARM64 instance types of the zone with prices and stock,
   and orders those with at least 8 vCPUs and 16 GB by price. The cheapest
   is tried first, the next ones on a capacity or quota error.
2. Creates the instance with Ubuntu 24.04 and a 100 GB volume.
3. Attaches Ubuntu Pro, installs the Anbox Cloud Appliance (latest stable),
   prepares the kernel modules, initialises the appliance and downloads
   the Android image.
4. Validates: ARM64, binder, appliance ready, LXD node online, storage
   pool, Android image, network, stream gateway, private listen address,
   TURN server, public HTTPS, viewer, ADB not public.
5. Seals the machine (deletes Android instances and gateway accounts,
   detaches Ubuntu Pro, removes the TLS key) and snapshots it.
6. Restores the snapshot on **another** instance, reconciles the public
   address and the certificate, attaches Pro again and repeats the
   validation. Only then is the artifact `reusable`.
7. Destroys both instances. The protected snapshot `anbox-arm64-<time>`
   remains.

A snapshot whose restore fails validation stays `captured`; `run` does not
use it.

### Why the snapshot survives a restore

An appliance initialised the usual way is bound to the address of the
machine it was installed on, and does not start on a copy. This client
initialises it on a fixed private address instead (`10.171.171.1` on a
dummy interface) and publishes only what a browser needs with firewall
rules that do not name the public address:

| Reachable from the Internet | Port |
|---|---|
| HTTPS: viewer page, session join | 443/tcp |
| TURN/STUN for WebRTC | 5349/tcp and udp |
| WebRTC media and TURN relay | 60000-61000/udp |
| SSH (key only) | 22/tcp |

Everything else listens only on the private address: the Anbox management
service, the stream gateway API, NATS, LXD, the dashboard and ADB. After a
restore the client sets the new public address in the appliance and the
node, and issues a new certificate.

## Security

- **Management and ADB are never public.** ADB is bridged on the appliance
  host for the duration of one command. `anbox adb` refuses `connect`,
  `tcpip`, `forward`, `reverse` and an interactive shell.
- **The stream needs a token** issued by the appliance's gateway, with an
  expiry. Stopping the appliance ends every session.
- **APKs are untrusted.** They run inside the Android container on a
  machine that holds no credential of yours except its Ubuntu Pro
  attachment, which is removed before the machine is destroyed or
  snapshotted.
- **Secrets:** the Pro token reaches the guest in the environment of one
  command, never on a command line, and is not on the snapshot.

## Cost and limits

- **Estimates before, measurements after.** `prepare --dry-run` shows the
  hardware, its hourly price and the estimated duration and cost. `status`
  shows the running time and the estimated cost so far. These are
  estimates, never provider-reported billing.
- **Idle shutdown:** the running appliance is destroyed after 60 minutes
  without an `anbox` command, and 4 hours after it started in any case
  (`idle_shutdown_minutes`, `max_session_minutes`). The limits are
  enforced when an `anbox` command runs and by the supervisor
  (`scaleway-client supervisor run`). **Without a running supervisor
  nothing shuts the appliance down while you are away.** Watching a
  stream in the browser does not count as use.
- **Budgets** are checked before every instance is created.
- **The snapshot bills as storage** (about 0.12 EUR per day for 100 GB, an
  estimate) until `anbox destroy --delete-artifact`.

## Measured on 13 December 2026

`BASIC2-A8C-16G` (8 vCPUs, 16 GB, 0.1034 EUR per hour), `fr-par-2`,
Anbox Cloud Appliance 1.31.0, image `jammy:android15:arm64`. One or a few
runs each.

| Step | Time |
|---|---|
| `prepare`: build, validate, snapshot, restore proof | 7 to 14 min (two runs) |
| Restore of the appliance from the snapshot | 104 to 120 s |
| First run of an APK on a restored appliance (Android application built, instance started, app started) | 6 to 8.5 min in total |
| Clean run of another APK version on a running appliance | about 4.5 min |
| `--keep-state` replacement of the APK | 18 s |
| `stop` | about 1 min |

Most of a clean run is Anbox building the application image from the APK.
Use `--keep-state` when iterating on one app.

## Limitations

- One appliance, one Android instance at a time.
- Split APKs are installed with `adb install-multiple`; they are not
  turned into an Anbox application, so each such run starts from the
  instance's current state unless it is recreated.
- The stream was verified with headless Chromium, with a browser limited
  to the TURN relay, and by the owner from a phone behind a NAT.
- A self-signed certificate; no domain name or public CA.
- `anbox profile --from-adb` was tested with recorded output, not with a
  physical S22 Ultra.
- Zone fallback tries the next zone only when the first offers no fitting
  type. A snapshot is zonal: once the artifact exists, the appliance runs
  in its zone.
