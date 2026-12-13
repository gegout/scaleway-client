//! Recipe `anbox-arm64`, version `1`: an Anbox Cloud Appliance on an ARM64
//! guest that can be captured as a snapshot and restored on another
//! machine.
//!
//! The work on the guest is done by a fixed helper, `scwc-anbox`
//! (`anbox_arm64/scwc-anbox.sh`), that this recipe installs and then calls
//! with arguments. The helper uses the official tools only: `pro`,
//! `anbox-cloud-appliance`, `amc`, the stream gateway CLI, `adb`, `aapt`.
//! The browser view is the official Anbox Streaming SDK behind a small
//! page (`anbox_arm64/viewer.html`).
//!
//! What makes the image restorable (found and verified live on 13 December
//! 2026): every Anbox service listens on a stable private address on a
//! dummy interface, given to `anbox-cloud-appliance init --preseed`, and
//! only the public address is updated after a restore. An appliance
//! initialised on its public address does not survive a restore.
//!
//! The Ubuntu Pro token reaches the guest as an environment variable of
//! one command (delivered on standard input, never on a command line), is
//! used for `pro attach` and is not kept. `prepare_capture` detaches the
//! machine, so a snapshot holds no Pro identity; `restore_finalize`
//! attaches the restored machine again.

use crate::common::{
    Step, bad_value, fail, parse_version, probe_arch, probe_os, reject_unknown_keys,
    require_free_disk,
};
use async_trait::async_trait;
use scwc_application::ports::{
    GuestCommand, GuestContent, GuestOutput, InstallContext, InstallError, Installer,
    RecipeDescriptor, StepReport,
};
use scwc_domain::{EndpointDef, FailureClass, HealthCheck, HealthReport, Scheme, Timestamp};
use secrecy::SecretString;
use std::collections::BTreeMap;

pub const NAME: &str = "anbox-arm64";
pub const VERSION: &str = "1";
pub const SECRET_PRO_TOKEN: &str = "ubuntu_pro_token";

/// The guest helper and the viewer page, fixed text shipped in the binary.
pub const HELPER: &str = include_str!("anbox_arm64/scwc-anbox.sh");
pub const VIEWER: &str = include_str!("anbox_arm64/viewer.html");

pub const HELPER_PATH: &str = "/usr/local/bin/scwc-anbox";
pub const VIEWER_PATH: &str = "/var/www/scwc/view/index.html";
pub const PROFILE_PATH: &str = "/etc/scwc-anbox/profile.env";
/// Where APKs and outputs live on the guest.
pub const APK_DIR: &str = "/srv/scwc-anbox/apk";
pub const OUT_DIR: &str = "/srv/scwc-anbox/out";
/// Path of the viewer under the public HTTPS endpoint.
pub const VIEW_PATH: &str = "/scwc/view/";

const PACKAGES: [&str; 7] = [
    "nginx", "openssl", "nftables", "adb", "aapt", "python3", "curl",
];

/// Parameter keys. All but `storage_gb` describe the device profile.
const KEYS: [&str; 13] = [
    "storage_gb",
    "profile_name",
    "reference_device",
    "image",
    "native_width",
    "native_height",
    "stream_width",
    "stream_height",
    "density",
    "fps",
    "cpus",
    "memory_gb",
    "disk_gb",
];

#[derive(Debug, Clone)]
struct Params {
    storage_gb: u32,
    image: String,
    profile_env: String,
}

fn is_image(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'.' | b'_'))
}

fn is_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'.' | b'_' | b'/' | b'(' | b')')
        })
}

fn parse_params(step: &str, raw: &BTreeMap<String, String>) -> Result<Params, InstallError> {
    reject_unknown_keys(step, raw, &KEYS)?;
    let need = |key: &str| {
        raw.get(key).map(String::as_str).ok_or_else(|| {
            fail(
                step,
                FailureClass::Configuration,
                format!("parameter {key} is required"),
            )
        })
    };
    let number = |key: &str, low: u32, high: u32| -> Result<u32, InstallError> {
        let value = need(key)?;
        value
            .parse::<u32>()
            .ok()
            .filter(|n| (low..=high).contains(n))
            .ok_or_else(|| bad_value(step, key, value, &format!("a number from {low} to {high}")))
    };
    let image = need("image")?;
    if !is_image(image) {
        return Err(bad_value(
            step,
            "image",
            image,
            "an Anbox image name such as jammy:android15:arm64",
        ));
    }
    let profile_name = need("profile_name")?;
    let reference = need("reference_device")?;
    for (key, value) in [
        ("profile_name", profile_name),
        ("reference_device", reference),
    ] {
        if !is_label(value) {
            return Err(bad_value(
                step,
                key,
                value,
                "letters, digits, spaces and . - _ / ( )",
            ));
        }
    }
    // The file is sourced by the helper: every value was validated above
    // or is a number, and text values are double-quoted.
    let profile_env = format!(
        "PROFILE_NAME=\"{profile_name}\"\nREFERENCE_DEVICE=\"{reference}\"\nIMAGE=\"{image}\"\n\
         NATIVE_WIDTH={}\nNATIVE_HEIGHT={}\nSTREAM_WIDTH={}\nSTREAM_HEIGHT={}\nDENSITY={}\nFPS={}\n\
         CPUS={}\nMEMORY_GB={}\nDISK_GB={}\n",
        number("native_width", 240, 7680)?,
        number("native_height", 240, 7680)?,
        number("stream_width", 240, 7680)?,
        number("stream_height", 240, 7680)?,
        number("density", 80, 800)?,
        number("fps", 5, 120)?,
        number("cpus", 1, 64)?,
        number("memory_gb", 1, 256)?,
        number("disk_gb", 4, 512)?,
    );
    Ok(Params {
        storage_gb: number("storage_gb", 20, 2000)?,
        image: image.to_owned(),
        profile_env,
    })
}

fn helper(args: &[&str], timeout: u64) -> GuestCommand {
    let mut argv = vec![HELPER_PATH.to_owned()];
    argv.extend(args.iter().map(|a| (*a).to_owned()));
    GuestCommand::new(argv).sudo().timeout(timeout)
}

async fn put(
    step: &mut Step<'_>,
    ctx: &InstallContext,
    path: &str,
    bytes: Vec<u8>,
    mode: u32,
) -> Result<(), InstallError> {
    match ctx
        .guest
        .upload(&ctx.target, GuestContent::Bytes(bytes), path, mode, true)
        .await
    {
        Ok(()) => {
            step.note(&format!("wrote {path} (mode {mode:o})"));
            Ok(())
        }
        Err(e) => Err(step.err(
            e.class,
            &format!("could not write {path} on the guest: {}", e.message),
        )),
    }
}

/// Helper, viewer and profile. Uploaded at install and again at every
/// restore, so that an old snapshot runs with the current client's files.
async fn put_files(
    step: &mut Step<'_>,
    ctx: &InstallContext,
    p: &Params,
) -> Result<(), InstallError> {
    put(step, ctx, HELPER_PATH, HELPER.as_bytes().to_vec(), 0o755).await?;
    put(step, ctx, VIEWER_PATH, VIEWER.as_bytes().to_vec(), 0o644).await?;
    put(
        step,
        ctx,
        PROFILE_PATH,
        p.profile_env.clone().into_bytes(),
        0o644,
    )
    .await
}

/// `pro attach` with the token in the command's environment.
async fn pro_attach(step: &mut Step<'_>, ctx: &InstallContext) -> Result<(), InstallError> {
    let token = ctx.secrets.get(SECRET_PRO_TOKEN).ok_or_else(|| {
        step.err(
            FailureClass::Configuration,
            &format!(
                "the Ubuntu Pro token (reference name: {SECRET_PRO_TOKEN}) was not supplied; \
                 Anbox Cloud needs an Ubuntu Pro subscription"
            ),
        )
    })?;
    let out = step
        .run_ok(helper(&["pro-attach"], 600).env("PRO_TOKEN", token.clone()))
        .await?;
    step.note(&format!("Ubuntu Pro: {}", out.stdout.trim()));
    Ok(())
}

/// Parse the helper's `{"checks":[{"name","ok","detail"}]}`.
pub fn parse_checks(stdout: &str) -> Option<Vec<HealthCheck>> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let checks = value.get("checks")?.as_array()?;
    checks
        .iter()
        .map(|c| {
            Some(HealthCheck {
                name: c.get("name")?.as_str()?.to_owned(),
                ok: c.get("ok")?.as_bool()?,
                detail: c.get("detail")?.as_str()?.to_owned(),
            })
        })
        .collect()
}

/// Parse a flat JSON object of strings into a map; other values are
/// rendered as JSON text.
pub fn parse_object(stdout: &str) -> Option<BTreeMap<String, String>> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    Some(
        value
            .as_object()?
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                )
            })
            .collect(),
    )
}

fn last_line(out: &GuestOutput) -> String {
    out.stdout.lines().last().unwrap_or_default().to_owned()
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AnboxArm64;

#[async_trait]
impl Installer for AnboxArm64 {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: NAME.to_owned(),
            version: VERSION.to_owned(),
            supported_os: vec!["ubuntu-24.04".to_owned()],
            supported_architectures: vec!["aarch64".to_owned()],
            requires_root: true,
            secret_refs: vec![SECRET_PRO_TOKEN.to_owned()],
            network_needs: vec![
                "outbound HTTPS to Ubuntu Pro, the Snap Store, the Anbox image server and GitHub \
                 (Anbox Streaming SDK)"
                    .to_owned(),
                "inbound TCP 443 (viewer, dashboard, stream gateway join) and TCP/UDP 5349 and UDP \
                 60000-61000 (WebRTC); nothing else is published"
                    .to_owned(),
                "inbound TCP to the SSH port".to_owned(),
            ],
            min_disk_gb: 60,
            validation: "the helper's checks: arm64, binder, appliance, node_online, storage, \
                         image, network, gateway, listen_private, turn, public_https, \
                         public_gateway, sdk, adb_private"
                .to_owned(),
            recovery: "every step can be run again; prepare_capture removes the Android \
                       instances, the gateway accounts, the Ubuntu Pro attachment and the TLS \
                       key, and restore_finalize attaches Pro again and reconciles the public \
                       address and the certificate"
                .to_owned(),
            capture_supported: true,
            gated_steps: Vec::new(),
        }
    }

    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("preflight", &ctx.params)?;
        if !ctx.secrets.contains_key(SECRET_PRO_TOKEN) {
            return Err(fail(
                "preflight",
                FailureClass::Configuration,
                format!(
                    "the Ubuntu Pro token (reference name: {SECRET_PRO_TOKEN}) was not supplied"
                ),
            ));
        }
        let mut step = Step::new(ctx, "preflight");
        let arch = probe_arch(&mut step).await?;
        if arch != "aarch64" {
            return Err(step.err(
                FailureClass::Configuration,
                &format!("this recipe needs an ARM64 guest; this one is {arch}"),
            ));
        }
        let os = probe_os(&mut step).await?;
        if os.id != "ubuntu" || parse_version(&os.version_id) != Some((24, 4)) {
            return Err(step.err(
                FailureClass::Configuration,
                &format!(
                    "this recipe was validated on Ubuntu 24.04 only; this guest is {} {}",
                    os.id, os.version_id
                ),
            ));
        }
        require_free_disk(&mut step, "/", p.storage_gb + 10).await?;
        step.note(&format!(
            "ARM64, Ubuntu 24.04; Android image {}; storage pool {} GB",
            p.image, p.storage_gb
        ));
        Ok(step.finish(false))
    }

    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("install", &ctx.params)?;
        let mut step = Step::new(ctx, "install");
        step.run_ok(
            GuestCommand::new(["apt-get", "update", "-qq"])
                .sudo()
                .env(
                    "DEBIAN_FRONTEND",
                    SecretString::from("noninteractive".to_owned()),
                )
                .timeout(600),
        )
        .await?;
        let mut argv = vec!["apt-get", "install", "-y", "-qq"];
        argv.extend(PACKAGES);
        step.run_ok(
            GuestCommand::new(argv)
                .sudo()
                .env(
                    "DEBIAN_FRONTEND",
                    SecretString::from("noninteractive".to_owned()),
                )
                .timeout(1200),
        )
        .await?;
        put_files(&mut step, ctx, &p).await?;
        let out = step.run_ok(helper(&["host-setup"], 300)).await?;
        step.note(&last_line(&out));
        pro_attach(&mut step, ctx).await?;
        let out = step.run_ok(helper(&["install"], 1800)).await?;
        step.note(&last_line(&out));
        Ok(step.finish(true))
    }

    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("configure", &ctx.params)?;
        let mut step = Step::new(ctx, "configure");
        let storage = p.storage_gb.to_string();
        let out = step.run_ok(helper(&["init", &storage], 1800)).await?;
        step.note(&last_line(&out));
        let out = step.run_ok(helper(&["wait-image", &p.image], 2400)).await?;
        step.note(&last_line(&out));
        let out = step.run_ok(helper(&["install-viewer"], 300)).await?;
        step.note(&last_line(&out));
        step.run_ok(helper(&["reconcile"], 900).machine_output())
            .await?;
        step.note("public address, certificate and published ports reconciled");
        Ok(step.finish(true))
    }

    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        parse_params("validate", &ctx.params)?;
        let mut step = Step::new(ctx, "validate");
        let out = step
            .run_ok(helper(&["validate"], 600).machine_output())
            .await?;
        let checks = parse_checks(&out.stdout).ok_or_else(|| {
            step.err(
                FailureClass::Contract,
                "the guest helper did not return its checks as JSON",
            )
        })?;
        let checks = checks
            .into_iter()
            .map(|c| HealthCheck {
                detail: step.clean(&c.detail),
                ..c
            })
            .collect();
        Ok(HealthReport {
            checks,
            checked_at: Timestamp(0),
        })
    }

    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        parse_params("prepare_capture", &ctx.params)?;
        let mut step = Step::new(ctx, "prepare_capture");
        let out = step.run_ok(helper(&["seal"], 900)).await?;
        step.note(&last_line(&out));
        Ok(step.finish(true))
    }

    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        let p = parse_params("restore_finalize", &ctx.params)?;
        let mut step = Step::new(ctx, "restore_finalize");
        put_files(&mut step, ctx, &p).await?;
        pro_attach(&mut step, ctx).await?;
        let out = step
            .run_ok(helper(&["reconcile"], 900).machine_output())
            .await?;
        let facts = parse_object(&out.stdout).unwrap_or_default();
        step.note(&format!(
            "reconciled: public address {}, address changed: {}",
            facts
                .get("public_address")
                .map_or("unknown", String::as_str),
            facts
                .get("address_changed")
                .map_or("unknown", String::as_str),
        ));
        Ok(step.finish(true))
    }

    async fn discover_endpoints(
        &self,
        _ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        Ok(vec![EndpointDef {
            name: "viewer".to_owned(),
            scheme: Scheme::Https,
            port: 443,
            base_path: VIEW_PATH.to_owned(),
        }])
    }

    async fn facts(&self, ctx: &InstallContext) -> Result<BTreeMap<String, String>, InstallError> {
        parse_params("facts", &ctx.params)?;
        let mut step = Step::new(ctx, "facts");
        let out = step
            .run_ok(helper(&["facts"], 300).machine_output())
            .await?;
        parse_object(&out.stdout).ok_or_else(|| {
            step.err(
                FailureClass::Contract,
                "the guest helper did not return its facts as JSON",
            )
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn params() -> BTreeMap<String, String> {
        [
            ("storage_gb", "64"),
            ("profile_name", "anbox-cloud-s22-ultra"),
            ("reference_device", "Samsung Galaxy S22 Ultra SM-S908B/DS"),
            ("image", "jammy:android15:arm64"),
            ("native_width", "1440"),
            ("native_height", "3088"),
            ("stream_width", "1080"),
            ("stream_height", "2316"),
            ("density", "450"),
            ("fps", "30"),
            ("cpus", "4"),
            ("memory_gb", "8"),
            ("disk_gb", "16"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into()
    }

    #[test]
    fn profile_file_is_built_from_validated_values_only() {
        let p = parse_params("t", &params()).unwrap();
        assert_eq!(p.storage_gb, 64);
        assert!(p.profile_env.contains("IMAGE=\"jammy:android15:arm64\"\n"));
        assert!(
            p.profile_env
                .contains("STREAM_WIDTH=1080\nSTREAM_HEIGHT=2316\nDENSITY=450\nFPS=30\n")
        );
        assert!(
            p.profile_env
                .contains("REFERENCE_DEVICE=\"Samsung Galaxy S22 Ultra SM-S908B/DS\"\n")
        );
        // Nothing that could act as shell text gets into the sourced file.
        for (key, bad) in [
            ("image", "x\"; reboot; \""),
            ("profile_name", "a$(reboot)"),
            ("reference_device", "a`id`"),
            ("fps", "30; reboot"),
            ("density", "9000"),
        ] {
            let mut raw = params();
            raw.insert(key.to_owned(), bad.to_owned());
            assert!(parse_params("t", &raw).is_err(), "{key}");
        }
        let mut raw = params();
        raw.insert("surprise".to_owned(), "1".to_owned());
        assert!(parse_params("t", &raw).is_err());
        raw = params();
        raw.remove("image");
        assert!(parse_params("t", &raw).is_err());
    }

    #[test]
    fn helper_output_is_parsed_strictly() {
        let checks = parse_checks(
            r#"{"checks":[{"name":"arm64","ok":true,"detail":"machine aarch64"},{"name":"binder","ok":false,"detail":"none"}]}"#,
        )
        .unwrap();
        assert_eq!(checks.len(), 2);
        assert!(checks[0].ok && !checks[1].ok);
        assert!(parse_checks("not json").is_none());
        assert!(parse_checks(r#"{"checks":[{"name":"x"}]}"#).is_none());
        let facts =
            parse_object(r#"{"architecture":"aarch64","address_changed":true,"n":3}"#).unwrap();
        assert_eq!(facts["architecture"], "aarch64");
        assert_eq!(facts["address_changed"], "true");
        assert_eq!(facts["n"], "3");
    }

    #[test]
    fn shipped_helper_and_viewer_are_what_the_recipe_expects() {
        assert!(HELPER.starts_with("#!/bin/bash"));
        for command in [
            "host-setup",
            "pro-attach",
            "pro-detach",
            "install",
            "init",
            "wait-image",
            "install-viewer",
            "reconcile",
            "validate",
            "facts",
            "seal",
            "apk-inspect",
            "run",
            "session",
            "status",
            "events",
            "logs",
            "screenshot",
            "adb",
            "stop",
        ] {
            assert!(HELPER.contains(&format!("  {command}) ")), "{command}");
        }
        // The management APIs stay on the private address, and the token
        // travels in the URL fragment only.
        assert!(HELPER.contains("LISTEN=10.171.171.1"));
        assert!(VIEWER.contains("location.hash"));
        assert!(VIEWER.contains("AnboxStreamGatewayConnector"));
        assert!(!VIEWER.contains("location.search"));
    }
}
