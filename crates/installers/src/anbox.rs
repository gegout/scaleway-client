//! Recipe `anbox-cloud-appliance`, version `1` (BUILD-04).
//!
//! The steps follow the Canonical tutorial "Install the appliance" and the
//! Ubuntu Pro Client documentation. The sources are listed in
//! `docs/installers.md`.
//!
//! Limits that are stated, not hidden:
//! * Scaleway is not named as a supported or certified platform in the
//!   documentation that was read. Nothing here assumes it is.
//! * Capturing and cloning an attached, initialized appliance is not
//!   verified as supported (entitlement, machine identity). Capture and
//!   restore are gated (OD-3).
//! * The tutorial applies a script generated on the guest with
//!   `prepare-node-script | sudo bash -ex`. This recipe never pipes guest
//!   output into a shell, so that step is gated.

use crate::common::{
    EXIT_NOT_FOUND, Step, bad_value, fail, gated, parse_version, probe_arch, probe_os, probe_time,
    reject_unknown_keys, require_free_disk, snap_installed,
};
use async_trait::async_trait;
use scwc_application::ports::{
    GuestCommand, InstallContext, InstallError, Installer, RecipeDescriptor, StepReport,
};
use scwc_domain::{EndpointDef, FailureClass, HealthCheck, HealthReport, Scheme};
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;

pub const NAME: &str = "anbox-cloud-appliance";
pub const VERSION: &str = "1";
/// Name of the secret reference that holds the Ubuntu Pro token.
pub const PRO_TOKEN_REF: &str = "ubuntu_pro_token";

const SERVICE: &str = "anbox-cloud";
const APPLIANCE: &str = "anbox-cloud-appliance";
/// Requirements page: "64 bit x86 or Arm CPU with >= 4 CPU cores".
const MIN_CPUS: u32 = 4;
/// Requirements page: "8 GB of memory". A guest sold as 8 GB reports a
/// little less, so the threshold is 7.5 million kB.
const MIN_MEM_KB: u64 = 7_500_000;
/// Requirements page: "30 GB of free disk space on the main disk".
const MIN_DISK_GB: u32 = 30;
/// Root-only tmpfs path for the documented attach configuration file.
const ATTACH_CONFIG: &str = "/run/scwc-pro-attach.yaml";
/// Marker written by this recipe after a successful `init`.
const INIT_MARKER: &str = "/var/lib/scwc-installers/anbox-cloud-appliance.init-done";

const KEYS: [&str; 3] = ["gpu", "require_kvm", "node_prepared"];

const GATE_PREPARE_NODE: &str = "configure.prepare_node";
const GATE_PREPARE_CAPTURE: &str = "prepare_capture";
const GATE_RESTORE: &str = "restore_finalize";

const WHY_PREPARE_NODE: &str = "the tutorial installs kernel modules and GPU drivers by piping a \
     script generated on the guest into a root shell (`anbox-cloud-appliance prepare-node-script \
     | sudo bash -ex`). This recipe does not execute guest output and does not use a shell. \
     Apply the reviewed script by a supplied recipe or in the base image, then set \
     node_prepared=yes; initialization runs only after that";
const WHY_CAPTURE: &str = "cloning an Ubuntu Pro attached and initialized Anbox Cloud appliance \
     is not verified as supported: the documentation read does not cover the appliance's \
     entitlement, certificates and machine identity on a clone, and Scaleway is not named as a \
     supported platform. Use the reproducible install recipe on each guest instead";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gpu {
    None,
    Nvidia,
}

#[derive(Debug, Clone, Copy)]
struct Params {
    gpu: Gpu,
    require_kvm: bool,
    node_prepared: bool,
}

fn parse_params(step: &str, raw: &BTreeMap<String, String>) -> Result<Params, InstallError> {
    reject_unknown_keys(step, raw, &KEYS)?;
    let get = |key: &str| raw.get(key).map(String::as_str);
    let gpu = match get("gpu") {
        None | Some("none") => Gpu::None,
        Some("nvidia") => Gpu::Nvidia,
        Some(other) => return Err(bad_value(step, "gpu", other, "none or nvidia")),
    };
    let require_kvm = match get("require_kvm") {
        None | Some("false") => false,
        Some("true") => true,
        Some(other) => return Err(bad_value(step, "require_kvm", other, "true or false")),
    };
    let node_prepared = match get("node_prepared") {
        None | Some("no") => false,
        Some("yes") => true,
        Some(other) => return Err(bad_value(step, "node_prepared", other, "yes or no")),
    };
    Ok(Params {
        gpu,
        require_kvm,
        node_prepared,
    })
}

/// The token goes into a one-line YAML file. Only plain letters and digits
/// are accepted, so the value cannot change the structure of that file. The
/// error never contains the value.
fn pro_token<'a>(step: &str, ctx: &'a InstallContext) -> Result<&'a SecretString, InstallError> {
    let Some(token) = ctx.secrets.get(PRO_TOKEN_REF) else {
        return Err(fail(
            step,
            FailureClass::Configuration,
            format!("a required credential was not provided (reference name: {PRO_TOKEN_REF})"),
        ));
    };
    let value = token.expose_secret();
    let ok = (16..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric());
    if !ok {
        return Err(fail(
            step,
            FailureClass::Configuration,
            format!(
                "the credential (reference name: {PRO_TOKEN_REF}) is not well formed: 16 to 128 \
                 letters and digits are expected; the value is not shown"
            ),
        ));
    }
    Ok(token)
}

/// `data.attributes` of a successful `pro api` response.
fn pro_api_attributes(stdout: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(stdout).ok()?;
    if value.get("result")?.as_str()? != "success" {
        return None;
    }
    value.get("data")?.get("attributes").cloned()
}

/// Fixed program run on the guest for `pro api <endpoint>`. The endpoint is
/// its only argument. It prints `result` and `data.attributes` and drops
/// the rest (warnings, metadata), so the line stays short: observed live,
/// a "new version available" warning made the raw line longer than the
/// bound on guest output, and it arrived cut.
pub const PRO_API_PROBE: &str = r#"import json, subprocess, sys
done = subprocess.run(["pro", "api", sys.argv[1]], capture_output=True, text=True)
try:
    doc = json.loads(done.stdout)
except ValueError:
    sys.exit(done.returncode or 1)
print(json.dumps({"result": doc.get("result"), "data": {"attributes": (doc.get("data") or {}).get("attributes")}}))
sys.exit(done.returncode)
"#;

fn pro_api(endpoint: &str) -> GuestCommand {
    // The program travels on standard input; argv carries no code.
    GuestCommand::new(["python3", "-", endpoint])
        .stdin_secret(SecretString::from(PRO_API_PROBE.to_owned()))
        .timeout(120)
}

/// Entitlement of the `anbox-cloud` service in `pro status --format json`.
/// Fixed program run on the guest. It prints the `anbox-cloud` entry of
/// `pro status --all --format json` in the same shape, reduced to the
/// `name` and `entitled` fields. It takes no input from this client.
pub const ENTITLEMENT_PROBE: &str = r#"import json, subprocess
raw = subprocess.run(["pro", "status", "--all", "--format", "json"], capture_output=True, text=True).stdout
services = json.loads(raw).get("services", [])
print(json.dumps({"services": [{"name": s.get("name"), "entitled": s.get("entitled")} for s in services if s.get("name") == "anbox-cloud"]}))
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entitlement {
    Yes,
    No,
    Unknown,
}

fn parse_entitlement(stdout: &str) -> Entitlement {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return Entitlement::Unknown;
    };
    let service = value
        .get("services")
        .and_then(|s| s.as_array())
        .and_then(|list| {
            list.iter()
                .find(|s| s.get("name").and_then(|n| n.as_str()) == Some(SERVICE))
        });
    match service
        .and_then(|s| s.get("entitled"))
        .and_then(|e| e.as_str())
    {
        Some("yes") => Entitlement::Yes,
        Some("no") => Entitlement::No,
        _ => Entitlement::Unknown,
    }
}

fn check(name: &str, ok: bool, detail: String) -> HealthCheck {
    HealthCheck {
        name: name.to_owned(),
        ok,
        detail,
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AnboxCloudAppliance;

impl AnboxCloudAppliance {
    async fn is_attached(step: &mut Step<'_>) -> Result<bool, InstallError> {
        let out = step.run(pro_api("u.pro.status.is_attached.v1")).await?;
        if out.exit_code == EXIT_NOT_FOUND {
            return Err(step.err(
                FailureClass::Contract,
                "prerequisite missing: the Ubuntu Pro client (pro) is not available on the guest",
            ));
        }
        if !out.success() {
            return Err(step.command_failed("pro api u.pro.status.is_attached.v1", &out));
        }
        pro_api_attributes(&out.stdout)
            .and_then(|a| a.get("is_attached")?.as_bool())
            .ok_or_else(|| {
                step.err(
                    FailureClass::Contract,
                    "Ubuntu Pro attachment is unknown: unexpected output from pro api",
                )
            })
    }

    async fn service_enabled(step: &mut Step<'_>) -> Result<bool, InstallError> {
        let out = step
            .run_ok(pro_api("u.pro.status.enabled_services.v1"))
            .await?;
        let attributes = pro_api_attributes(&out.stdout);
        let names = attributes
            .as_ref()
            .and_then(|a| a.get("enabled_services")?.as_array());
        let Some(names) = names else {
            return Err(step.err(
                FailureClass::Contract,
                "enabled Ubuntu Pro services are unknown: unexpected output from pro api",
            ));
        };
        Ok(names
            .iter()
            .any(|s| s.get("name").and_then(|n| n.as_str()) == Some(SERVICE)))
    }

    async fn require_entitlement(step: &mut Step<'_>) -> Result<(), InstallError> {
        // Observed live (Ubuntu 24.04, 12 December 2026): the status is one
        // JSON line of several kilobytes, longer than the bound on a line of
        // guest output, so it arrived cut and could not be parsed. A fixed
        // probe reduces it on the guest to the one service entry.
        let out = step
            .run_ok(
                // The fixed program travels on standard input; the argument
                // vector carries no code.
                GuestCommand::new(["python3", "-"])
                    .stdin_secret(SecretString::from(ENTITLEMENT_PROBE.to_owned()))
                    .timeout(120),
            )
            .await?;
        match parse_entitlement(&out.stdout) {
            Entitlement::Yes => {
                step.note("ubuntu pro: subscription is entitled to anbox-cloud");
                Ok(())
            }
            Entitlement::No => Err(step.err(
                FailureClass::Permission,
                "the attached Ubuntu Pro subscription is not entitled to anbox-cloud. An Ubuntu \
                 Pro (Infra-only) subscription does not work",
            )),
            Entitlement::Unknown => Err(step.err(
                FailureClass::Contract,
                "the anbox-cloud entitlement is unknown: pro status --all --format json does not list \
                 the service with an entitled field, or python3 is missing on the guest",
            )),
        }
    }

    /// Attach with the documented `--attach-config` file. The token travels
    /// on stdin into a root-only file on tmpfs and is never in argv. The
    /// file is removed whether or not the attach worked.
    async fn attach(step: &mut Step<'_>, token: &SecretString) -> Result<(), InstallError> {
        step.run_ok(
            GuestCommand::new([
                "install",
                "-m",
                "0600",
                "-o",
                "root",
                "-g",
                "root",
                "/dev/null",
                ATTACH_CONFIG,
            ])
            .sudo()
            .timeout(30),
        )
        .await?;
        let config = SecretString::from(format!("token: {}\n", token.expose_secret()));
        let written = step
            .run_ok(
                GuestCommand::new(["dd", &format!("of={ATTACH_CONFIG}"), "status=none"])
                    .sudo()
                    .stdin_secret(config)
                    .timeout(30),
            )
            .await;
        let attached = match written {
            Ok(_) => {
                step.run(
                    GuestCommand::new(["pro", "attach", "--attach-config", ATTACH_CONFIG])
                        .sudo()
                        .timeout(900),
                )
                .await
            }
            Err(e) => Err(e),
        };
        let removed = step
            .run_ok(
                GuestCommand::new(["rm", "-f", ATTACH_CONFIG])
                    .sudo()
                    .timeout(30),
            )
            .await;
        let out = attached?;
        removed?;
        // Documented exit codes: 0 attached, 1 error, 2 already attached.
        match out.exit_code {
            0 => {
                step.note("ubuntu pro: machine attached");
                Ok(())
            }
            2 => {
                step.note("ubuntu pro: machine was already attached");
                Ok(())
            }
            _ => Err(step.command_failed("pro attach --attach-config", &out)),
        }
    }
}

#[async_trait]
impl Installer for AnboxCloudAppliance {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: NAME.to_owned(),
            version: VERSION.to_owned(),
            supported_os: vec![
                "ubuntu-22.04 (server or cloud image, dedicated guest)".to_owned(),
                "ubuntu-24.04 (server or cloud image, dedicated guest)".to_owned(),
            ],
            supported_architectures: vec!["x86_64".to_owned(), "aarch64".to_owned()],
            requires_root: true,
            secret_refs: vec![PRO_TOKEN_REF.to_owned()],
            network_needs: vec![
                "outbound HTTPS from the guest to Ubuntu Pro, the Snap Store and the Ubuntu \
                 archive"
                    .to_owned(),
                "inbound HTTPS (443) for the dashboard, plus the ports of the Anbox Cloud \
                 network ports reference; this recipe opens no firewall rule"
                    .to_owned(),
                "Scaleway is not named as a supported or certified platform in the \
                 documentation; no certification is assumed"
                    .to_owned(),
            ],
            min_disk_gb: MIN_DISK_GB,
            validation: "the snap anbox-cloud-appliance is installed, the Ubuntu Pro service \
                         anbox-cloud is enabled, and `anbox-cloud-appliance status --format \
                         json` exits 0 with JSON output. The fields of that output are not \
                         documented and are not interpreted"
                .to_owned(),
            recovery: "attach and enable are idempotent and can be run again; initialization \
                       runs once and is recorded by a marker file; the appliance takes over the \
                       whole guest, so a failed build is discarded, not repaired; capture and \
                       restore are gated"
                .to_owned(),
            capture_supported: false,
            gated_steps: vec![
                format!("{GATE_PREPARE_NODE}: {WHY_PREPARE_NODE}"),
                format!("{GATE_PREPARE_CAPTURE}: {WHY_CAPTURE}"),
                format!("{GATE_RESTORE}: {WHY_CAPTURE}"),
            ],
        }
    }

    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = parse_params("preflight", &ctx.params)?;
        if ctx.secrets.contains_key(PRO_TOKEN_REF) {
            pro_token("preflight", ctx)?;
        }
        let mut step = Step::new(ctx, "preflight");

        let os = probe_os(&mut step).await?;
        let version = parse_version(&os.version_id);
        if os.id != "ubuntu" || !matches!(version, Some((22, 4)) | Some((24, 4))) {
            return Err(step.err(
                FailureClass::Configuration,
                &format!(
                    "unsupported operating system {} {}: the appliance supports Ubuntu 22.04 \
                     LTS and Ubuntu 24.04 LTS",
                    os.id, os.version_id
                ),
            ));
        }
        step.note(&format!("os: {} {}", os.id, os.version_id));

        let arch = probe_arch(&mut step).await?;
        if arch != "x86_64" && arch != "aarch64" {
            return Err(step.err(
                FailureClass::Configuration,
                &format!("unsupported architecture {arch}: a 64 bit x86 or Arm CPU is required"),
            ));
        }
        step.note(&format!("arch: {arch}"));

        let nproc = step
            .run_ok(GuestCommand::new(["nproc"]).timeout(30))
            .await?;
        let cpus = nproc
            .stdout
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n < 4096);
        let Some(cpus) = cpus else {
            return Err(step.err(
                FailureClass::Contract,
                "CPU count is unknown: unexpected output from nproc",
            ));
        };
        if cpus < MIN_CPUS {
            return Err(step.err(
                FailureClass::Configuration,
                &format!("{cpus} CPU cores found, at least {MIN_CPUS} are required"),
            ));
        }
        step.note(&format!("cpu: {cpus} cores"));

        let meminfo = step
            .run_ok(GuestCommand::new(["cat", "/proc/meminfo"]).timeout(30))
            .await?;
        let mem_kb = meminfo.stdout.lines().take(100).find_map(|l| {
            let rest = l.strip_prefix("MemTotal:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        });
        let Some(mem_kb) = mem_kb else {
            return Err(step.err(
                FailureClass::Contract,
                "memory size is unknown: /proc/meminfo has no MemTotal",
            ));
        };
        if mem_kb < MIN_MEM_KB {
            return Err(step.err(
                FailureClass::Configuration,
                &format!("{mem_kb} kB of memory found, 8 GB are required"),
            ));
        }
        step.note(&format!("memory: {mem_kb} kB"));

        require_free_disk(&mut step, "/", MIN_DISK_GB).await?;

        // "/dev/kvm must be available" applies to virtualized Android images.
        let kvm = step
            .run(GuestCommand::new(["test", "-e", "/dev/kvm"]).timeout(30))
            .await?;
        match (kvm.exit_code, params.require_kvm) {
            (0, _) => step.note("virtualization: /dev/kvm is present"),
            (1, false) => step.note(
                "virtualization: /dev/kvm is absent; images with virtualized Android will not \
                 run (require_kvm=false)",
            ),
            (1, true) => {
                return Err(step.err(
                    FailureClass::Configuration,
                    "/dev/kvm is absent and require_kvm=true",
                ));
            }
            _ => {
                return Err(step.err(
                    FailureClass::Contract,
                    "virtualization support is unknown: the /dev/kvm test did not run",
                ));
            }
        }
        step.note(
            "kernel: the binder module comes from the gated prepare-node step; it is not checked \
             here",
        );

        match params.gpu {
            Gpu::None => step.note("gpu: not required (gpu=none), not probed"),
            Gpu::Nvidia => {
                let lspci = step.run(GuestCommand::new(["lspci"]).timeout(30)).await?;
                if lspci.exit_code == EXIT_NOT_FOUND {
                    return Err(step.err(
                        FailureClass::Contract,
                        "GPU presence is unknown: lspci is not available on the guest",
                    ));
                }
                if !lspci.success() {
                    return Err(step.command_failed("lspci", &lspci));
                }
                let found = lspci.stdout.lines().take(500).any(|l| {
                    let l = l.to_ascii_lowercase();
                    l.contains("nvidia") && (l.contains("vga") || l.contains("3d controller"))
                });
                if !found {
                    return Err(step.err(
                        FailureClass::Configuration,
                        "gpu=nvidia but lspci lists no NVIDIA display device",
                    ));
                }
                step.note(
                    "gpu: NVIDIA device present; the driver comes from the gated prepare-node step",
                );
            }
        }

        if Self::is_attached(&mut step).await? {
            step.note("ubuntu pro: machine is attached");
            Self::require_entitlement(&mut step).await?;
        } else {
            pro_token("preflight", ctx)?;
            step.note(
                "ubuntu pro: machine is not attached; the credential is present; the \
                 entitlement is checked right after attach",
            );
        }
        Ok(step.finish(false))
    }

    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        parse_params("install", &ctx.params)?;
        let mut step = Step::new(ctx, "install");
        let mut changed = false;

        if Self::is_attached(&mut step).await? {
            step.note("ubuntu pro: machine is already attached; attach skipped");
        } else {
            let token = pro_token("install", ctx)?;
            Self::attach(&mut step, token).await?;
            changed = true;
        }
        Self::require_entitlement(&mut step).await?;

        if Self::service_enabled(&mut step).await? {
            step.note("ubuntu pro: anbox-cloud is already enabled; enable skipped");
        } else {
            step.run_ok(
                GuestCommand::new(["pro", "enable", SERVICE, "--assume-yes"])
                    .sudo()
                    .timeout(3600),
            )
            .await?;
            changed = true;
            if !Self::service_enabled(&mut step).await? {
                return Err(step.err(
                    FailureClass::Health,
                    "anbox-cloud is not listed as enabled after pro enable",
                ));
            }
        }

        match snap_installed(&mut step, APPLIANCE).await? {
            Some(row) => step.note(&format!(
                "snap {APPLIANCE} installed: version {}, revision {}",
                row.version, row.revision
            )),
            None => {
                return Err(step.err(
                    FailureClass::Health,
                    "the anbox-cloud-appliance snap is not installed after pro enable",
                ));
            }
        }
        Ok(step.finish(changed))
    }

    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let params = parse_params("configure", &ctx.params)?;
        if !params.node_prepared {
            return Err(gated(GATE_PREPARE_NODE, WHY_PREPARE_NODE));
        }
        let mut step = Step::new(ctx, "configure");
        step.note("node preparation: declared done by the operator (node_prepared=yes)");

        let marker = step
            .run(GuestCommand::new(["test", "-f", INIT_MARKER]).timeout(30))
            .await?;
        if marker.exit_code == 0 {
            step.note("appliance already initialized by this recipe; init skipped");
            return Ok(step.finish(false));
        }
        if marker.exit_code != 1 {
            return Err(step.command_failed("test -f", &marker));
        }
        // `--auto`: "Automatic (non-interactive) mode". It keeps every
        // default, including "No" for AMS API access for the login user.
        step.run_ok(
            GuestCommand::new([APPLIANCE, "init", "--auto"])
                .sudo()
                .timeout(3600),
        )
        .await?;
        step.run_ok(
            GuestCommand::new(["install", "-D", "-m", "0644", "/dev/null", INIT_MARKER])
                .sudo()
                .timeout(30),
        )
        .await?;
        step.note(
            "appliance initialized with defaults; dashboard user registration is an operator \
             action and was not run",
        );
        Ok(step.finish(true))
    }

    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        parse_params("validate", &ctx.params)?;
        let mut step = Step::new(ctx, "validate");
        let checked_at = probe_time(&mut step).await?;
        let mut checks = Vec::new();

        let snap = snap_installed(&mut step, APPLIANCE).await?;
        checks.push(check(
            "snap_installed",
            snap.is_some(),
            match &snap {
                Some(row) => format!(
                    "{APPLIANCE} version {} revision {}",
                    row.version, row.revision
                ),
                None => format!("{APPLIANCE} is not installed"),
            },
        ));

        let enabled = Self::service_enabled(&mut step).await?;
        checks.push(check(
            "pro_service_enabled",
            enabled,
            format!("ubuntu pro service {SERVICE} enabled: {enabled}"),
        ));

        let status = step
            .run(
                GuestCommand::new([APPLIANCE, "status", "--format", "json"])
                    .sudo()
                    .timeout(120),
            )
            .await?;
        let is_json =
            serde_json::from_str::<serde_json::Value>(&status.stdout).is_ok_and(|v| v.is_object());
        checks.push(check(
            "status_command",
            status.success() && is_json,
            format!(
                "`{APPLIANCE} status --format json` exit {}, JSON object: {is_json}. The output \
                 fields are not documented, so readiness fields are not interpreted",
                status.exit_code
            ),
        ));
        Ok(HealthReport { checks, checked_at })
    }

    async fn prepare_capture(&self, _ctx: &InstallContext) -> Result<StepReport, InstallError> {
        Err(gated(GATE_PREPARE_CAPTURE, WHY_CAPTURE))
    }

    async fn restore_finalize(&self, _ctx: &InstallContext) -> Result<StepReport, InstallError> {
        Err(gated(GATE_RESTORE, WHY_CAPTURE))
    }

    async fn discover_endpoints(
        &self,
        ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        parse_params("discover_endpoints", &ctx.params)?;
        // Tutorial: the dashboard is served at `https://<machine-address>`.
        Ok(vec![EndpointDef {
            name: "dashboard".to_owned(),
            scheme: Scheme::Https,
            port: 443,
            base_path: "/".to_owned(),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pro_api_envelope_is_read_as_documented() {
        let ok = r#"{"_schema_version":"v1","data":{"attributes":{"is_attached":true},"type":"IsAttached"},"errors":[],"result":"success"}"#;
        let attrs = pro_api_attributes(ok).unwrap();
        assert_eq!(
            attrs.get("is_attached").and_then(|v| v.as_bool()),
            Some(true)
        );
        let failed = r#"{"data":{"attributes":{"is_attached":true}},"result":"failure"}"#;
        assert!(pro_api_attributes(failed).is_none());
        assert!(pro_api_attributes("please run reboot").is_none());
    }

    #[test]
    fn entitlement_is_unknown_unless_stated() {
        let yes = r#"{"attached":true,"services":[{"name":"anbox-cloud","entitled":"yes","status":"disabled"}]}"#;
        assert_eq!(parse_entitlement(yes), Entitlement::Yes);
        let no = r#"{"services":[{"name":"anbox-cloud","entitled":"no"}]}"#;
        assert_eq!(parse_entitlement(no), Entitlement::No);
        assert_eq!(
            parse_entitlement(r#"{"services":[]}"#),
            Entitlement::Unknown
        );
        assert_eq!(parse_entitlement("garbage"), Entitlement::Unknown);
    }
}
