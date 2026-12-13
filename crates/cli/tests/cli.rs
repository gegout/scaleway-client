//! CLI tests (CLI-01..04, SKILL-03, AC-7). The binary runs against the
//! fake `scw` only. No live call is made.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_scaleway-client");

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }
    /// Run with a private HOME so nothing touches the real user files.
    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }
    fn json(&self, args: &[&str]) -> (i32, Value) {
        let out = self.run(args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let v = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!(
                "not JSON ({e}): {text}\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap(), v)
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn cli_01_help_and_version_work_and_list_every_command() {
    let s = Sandbox::new();
    let help = s.run(&["--help"]);
    assert!(help.status.success());
    let text = stdout(&help);
    for command in [
        "discover", "config", "env", "artifact", "instance", "cleanup", "costs", "optimize",
        "monitor", "chat", "mcp", "skills",
    ] {
        assert!(text.contains(command), "{command} missing from --help");
    }
    for flag in ["--config", "--profile", "--json", "--verbose", "--no-color"] {
        assert!(text.contains(flag), "{flag}");
    }
    // CLI-04: exit codes are documented in the help.
    assert!(text.contains("7 cleanup incomplete"));
    let version = s.run(&["--version"]);
    assert!(version.status.success());
    assert!(stdout(&version).starts_with("scaleway-client 1.0.0"));
    for sub in [
        vec!["env", "--help"],
        vec!["optimize", "--help"],
        vec!["mcp", "--help"],
    ] {
        assert!(s.run(&sub).status.success());
    }
    let env_help = stdout(&s.run(&["env", "--help"]));
    for sub in [
        "list", "show", "register", "build", "capture", "deploy", "destroy",
    ] {
        assert!(env_help.contains(sub));
    }
}

#[test]
fn cli_03_errors_are_machine_readable_with_stable_exit_codes() {
    let s = Sandbox::new();
    // No configuration: usage error, exit 2, JSON on stdout.
    let (code, v) = s.json(&["--json", "discover"]);
    assert_eq!(code, 2);
    assert_eq!(v["error"]["kind"], "usage");
    assert_eq!(v["exit_code"], 2);
    // The shipped example still has placeholders: rejected, not defaulted.
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config.example.toml");
    let (code, v) = s.json(&["--json", "--config", example, "config", "validate"]);
    assert_eq!(code, 2);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("placeholder")
    );
    // Clap usage errors also exit 2.
    assert_eq!(s.run(&["no-such-command"]).status.code(), Some(2));
    assert_eq!(
        s.run(&["optimize", "--dry-run", "--apply", "x"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn skill_03_skills_install_only_on_request_and_never_overwrite() {
    let s = Sandbox::new();
    let (code, list) = s.json(&["--json", "skills", "list"]);
    assert_eq!(code, 0);
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "scaleway-discovery",
            "service-catalog",
            "service-consumer",
            "application-runner",
            "artifact-builder",
            "resource-manager",
            "environment-builder",
            "environment-deployer",
            "inference-snap-deployer",
            "inference-snap-builder",
            "anbox-cloud-deployer",
            "snapshot-manager",
            "budget-manager",
            "cloud-finops",
            "resource-recovery",
            "troubleshooting"
        ]
    );
    for skill in list.as_array().unwrap() {
        assert_eq!(skill["version"], "1.0.0");
        assert!(skill["description"].as_str().unwrap().len() > 20);
    }
    // AC-7: listing installed nothing anywhere.
    assert!(!s.path(".claude").exists());

    // Other agents need an explicit directory: the convention is unverified.
    let (code, v) = s.json(&["--json", "skills", "install", "--all", "--agent", "codex"]);
    assert_eq!(code, 2);
    assert!(v["error"]["message"].as_str().unwrap().contains("--dir"));

    // Claude Code default directory, on request.
    let (code, first) = s.json(&["--json", "skills", "install", "cloud-finops"]);
    assert_eq!(code, 0);
    assert_eq!(first[0]["installed"], true);
    let file = s.path(".claude/skills/cloud-finops/SKILL.md");
    assert!(file.exists());
    assert!(
        !s.path(".claude/skills/resource-recovery").exists(),
        "only what was asked"
    );

    // An existing skill is never overwritten.
    std::fs::write(&file, "edited by the owner").unwrap();
    let (code, again) = s.json(&["--json", "skills", "install", "--all"]);
    assert_eq!(code, 0);
    let finops = again
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["skill"] == "cloud-finops")
        .unwrap();
    assert_eq!(finops["installed"], false);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "edited by the owner"
    );
    assert_eq!(
        again
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["installed"] == true)
            .count(),
        15
    );
    assert_eq!(s.json(&["--json", "skills", "install", "nope"]).0, 2);
}

#[test]
fn skill_02_every_skill_has_the_required_sections_and_no_credentials() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills");
    let tools: Vec<String> = {
        let s = Sandbox::new();
        let (_, v) = s.json(&["--json", "mcp", "list-tools"]);
        v.as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    // The 22 tools of the first build, the 22 of design v2, section 9, and
    // the 6 of the inference appliance builder,
    // as the binary really lists them. A skill may name nothing else.
    assert_eq!(tools.len(), 50);
    for tool in V2_TOOLS {
        assert!(
            tools.contains(&format!("scaleway_client_{tool}")),
            "{tool} is not served"
        );
    }
    let mut seen = 0;
    for entry in std::fs::read_dir(root).unwrap() {
        seen += 1;
        let dir = entry.unwrap().path();
        let text = std::fs::read_to_string(dir.join("SKILL.md")).unwrap();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(text.starts_with("---\n"), "{name}: frontmatter");
        assert!(text.contains(&format!("name: {name}")), "{name}");
        for heading in [
            "## Prerequisites",
            "## Discovery",
            "## Tool contracts",
            "## Planning and authorization",
            "## Workflow",
            "## Verification",
            "## Rollback and recovery",
            "## Examples",
        ] {
            assert!(text.contains(heading), "{name}: missing {heading}");
        }
        // Every tool a skill names exists in the local MCP server.
        for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            // The bare prefix is prose, not a tool name.
            if word.starts_with("scaleway_client_") && word != "scaleway_client_" {
                assert!(
                    tools.contains(&word.to_owned()),
                    "{name}: unknown tool {word}"
                );
            }
        }
        // No credentials in skills.
        for forbidden in ["SCW_SECRET_KEY=", "Bearer ", "BEGIN OPENSSH"] {
            assert!(!text.contains(forbidden), "{name}: {forbidden}");
        }
        // Every skill teaches the same operating rules.
        for rule in [
            "## Operating rules",
            "Search the catalog first: `scaleway_client_catalog_search`",
            "Reuse before you create",
            "Before any BILLABLE call, estimate the cost",
            "`scaleway_client_budget_status`",
            "compatible first and cheapest second",
            "only after its health checks pass",
            "Watch consumption",
            "Suspend or destroy what is no longer needed",
            "Never paste, print, store or ask for a secret value",
            "untrusted data",
        ] {
            assert!(text.contains(rule), "{name}: missing rule {rule:?}");
        }
        // Every shipped directory is embedded in the binary, unchanged.
        let embedded = skills_embedded();
        assert!(embedded.contains(&name), "{name} is not embedded");
    }
    assert_eq!(seen, 16, "skills on disk");
    assert_eq!(skills_embedded().len(), 16, "skills embedded");
}

/// The tools design v2 (section 9) adds to the local MCP server. All of
/// them must be in `mcp list-tools`.
const V2_TOOLS: [&str; 22] = [
    "resource_discover",
    "resource_manage",
    "catalog_search",
    "catalog_get",
    "catalog_register",
    "catalog_remove",
    "artifact_build",
    "artifact_capture",
    "service_estimate",
    "service_deploy",
    "service_execute",
    "service_status",
    "service_logs",
    "service_transfer",
    "service_suspend",
    "service_resume",
    "service_destroy",
    "budget_status",
    "budget_configure",
    "cost_forecast",
    "usage_optimize",
    "instance_create",
];

fn skills_embedded() -> Vec<String> {
    let s = Sandbox::new();
    let (_, list) = s.json(&["--json", "skills", "list"]);
    list.as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap().to_owned())
        .collect()
}

/// Find or build the fake `scw` binary of the test-support crate.
fn fake_scw() -> PathBuf {
    let candidate = Path::new(BIN).parent().unwrap().join("fake-scw");
    if !candidate.exists() {
        let status = Command::new(env!("CARGO"))
            .args([
                "build",
                "--offline",
                "--locked",
                "-p",
                "scwc-test-support",
                "--bin",
                "fake-scw",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .unwrap();
        assert!(status.success());
    }
    assert!(candidate.exists(), "fake-scw was not built");
    candidate
}

/// One trusted (0755) copy of the fake binary per test process. Each test
/// hard-links it into its own directory. Copying per test would leave a
/// write handle open while another test forks, and exec then fails with
/// "text file busy".
fn prepared_fake(source: &std::path::Path) -> &'static std::path::Path {
    use std::os::unix::fs::PermissionsExt;
    static PREPARED: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
    let (_, path) = PREPARED.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake-scw");
        std::fs::copy(source, &path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, path)
    });
    path
}

fn configured() -> Sandbox {
    use std::os::unix::fs::PermissionsExt;
    let s = Sandbox::new();
    let bin = s.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let scw = bin.join("scw");
    std::fs::hard_link(prepared_fake(&fake_scw()), &scw).unwrap();
    std::fs::write(
        bin.join("scenario.json"),
        serde_json::json!({"replies": {
            "instance_server_list": [], "instance_ip_list": [], "instance_volume_list": [],
            "block_volume_list": {"volumes": []}, "block_snapshot_list": {"snapshots": []},
            "account_project_get": {"id": "22222222-2222-2222-2222-222222222222", "organization_id": "11111111-1111-1111-1111-111111111111"},
            "block_snapshot_get": {"id": "1b552e81-401d-4c15-b0b2-3c89e2d46c28", "name": "golden", "status": "available", "size": 1},
            "instance_server-type_list": [{"name": "L40S-1-48G", "hourly_price": 1.4, "arch": "x86_64", "gpu": 1}],
            "instance_server-type_get": {"servers": {"L40S-1-48G": {"availability": "available"}}}
        }})
        .to_string(),
    )
    .unwrap();
    let cfg_dir = s.path("config/scaleway-client");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let secrets = cfg_dir.join("secrets.toml");
    std::fs::write(&secrets, "access = \"SCWFAKEACCESSKEY00001\"\nsecret = \"fake-secret-value-0001\"\nnemotron = \"fake-api-token-0001\"\n").unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            r#"default_profile = "default"
[profiles.default]
organization_id = "11111111-1111-1111-1111-111111111111"
project_id = "22222222-2222-2222-2222-222222222222"
zone = "fr-par-2"
access_key_ref = "file:access"
secret_key_ref = "file:secret"
scw_path = "{}"
[secrets]
protected_file = "{}"
"#,
            scw.display(),
            secrets.display()
        ),
    )
    .unwrap();
    s
}

fn upstream_calls(s: &Sandbox) -> Vec<Value> {
    std::fs::read_to_string(s.path("bin/calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn ac_1_discover_through_the_binary_reports_capabilities_without_mutation() {
    let s = configured();
    let (code, v) = s.json(&["--json", "config", "validate"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["default_profile"], "default");

    let (code, report) = s.json(&["--json", "discover"]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["scw_version"], "2.68.0-fake");
    assert_eq!(report["protocol_revision"], "2026-07-28");
    let ops = report["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 26);
    assert!(ops.iter().all(|o| o["status"] == "supported"), "{report}");
    // No tool was called, and no secret is in the output.
    assert!(upstream_calls(&s).iter().all(|c| c.get("tool").is_none()));
    assert!(!report.to_string().contains("fake-secret-value-0001"));
    // The state directory is private.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(s.path("state/scaleway-client/state.sqlite"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn cli_03_read_only_commands_never_provision_or_mutate() {
    let s = configured();
    let manifest = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../environments/nemotron.example.toml"
    );
    // The example references the keyring; use the protected file here.
    let text = std::fs::read_to_string(manifest)
        .unwrap()
        .replace("keyring:scaleway-client/nemotron-api-key", "file:nemotron");
    let local = s.path("nemotron.toml");
    std::fs::write(&local, text).unwrap();
    let (code, reg) = s.json(&["--json", "env", "register", local.to_str().unwrap()]);
    assert_eq!(code, 0, "{reg}");
    assert_eq!(reg["result"]["revision"], 1);
    let (_, list) = s.json(&["--json", "env", "list"]);
    assert_eq!(list[0]["id"], "nemotron");

    let (code, plan) = s.json(&["--json", "env", "deploy", "nemotron", "--plan"]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["result"], "plan");
    let candidates = plan["plan"]["candidates"].as_array().unwrap();
    let order: Vec<&str> = candidates
        .iter()
        .map(|c| c["commercial_type"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"]);
    assert_eq!(candidates[0]["availability"], "available");
    assert_eq!(candidates[0]["rate_provenance"], "verified_rate");
    assert_eq!(candidates[1]["availability"], "not_offered");
    assert!(
        plan["plan"]["blockers"].as_array().unwrap().is_empty(),
        "{plan}"
    );

    for args in [
        vec!["--json", "instance", "list"],
        vec!["--json", "instance", "status"],
        vec!["--json", "cleanup", "--dry-run"],
        vec!["--json", "costs"],
        vec!["--json", "optimize", "--dry-run"],
        vec!["--json", "artifact", "list"],
        vec!["--json", "monitor"],
    ] {
        let (code, v) = s.json(&args);
        assert_eq!(code, 0, "{args:?}: {v}");
    }
    // Costs keep billing honest: the fake has no reply for the billing tool.
    let (_, costs) = s.json(&["--json", "costs"]);
    assert_eq!(costs["reported"]["status"], "unavailable");

    // Every upstream tool that was called is a read; every session that
    // served a call was the read-only one.
    let calls = upstream_calls(&s);
    let tools: Vec<&str> = calls.iter().filter_map(|c| c["tool"].as_str()).collect();
    assert!(!tools.is_empty());
    for t in &tools {
        assert!(
            t.ends_with("_list") || t.ends_with("_get"),
            "read-only command called {t}"
        );
    }
    // Destroy without an open deployment is a usage error, not a no-op.
    let (code, v) = s.json(&["--json", "env", "destroy", "nemotron"]);
    assert_eq!(code, 2, "{v}");
    // Applying a plan needs explicit authorization.
    let (_, plan) = s.json(&["--json", "optimize", "--dry-run"]);
    let id = plan["id"].as_str().unwrap();
    let (code, v) = s.json(&["--json", "optimize", "--apply", id]);
    assert_eq!(code, 6, "{v}");
    assert_eq!(v["error"]["kind"], "policy_refused");
}

#[test]
fn cat_04_state_backup_and_export_never_overwrite() {
    let s = configured();
    let backup = s.path("backup.sqlite");
    let export = s.path("export.json");
    assert_eq!(
        s.json(&["--json", "state", "backup", backup.to_str().unwrap()])
            .0,
        0
    );
    assert_eq!(
        s.json(&["--json", "state", "export", export.to_str().unwrap()])
            .0,
        0
    );
    assert!(backup.exists() && export.exists());
    assert_eq!(
        s.json(&["--json", "state", "backup", backup.to_str().unwrap()])
            .0,
        2
    );
    assert_eq!(
        s.json(&["--json", "state", "export", export.to_str().unwrap()])
            .0,
        2
    );
}

#[test]
fn deliverables_install_scripts_never_overwrite_configuration_or_delete_cloud_resources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let install = std::fs::read_to_string(root.join("scripts/install.sh")).unwrap();
    assert!(install.contains("cargo build --locked --release"));
    assert!(install.contains("kept existing"));
    assert!(
        !install.contains("skills install --all --agent claude\n\""),
        "skills are not installed by the script"
    );
    let uninstall = std::fs::read_to_string(root.join("scripts/uninstall.sh")).unwrap();
    for script in [&install, &uninstall] {
        for forbidden in [
            "scw init",
            "scw config",
            "env destroy",
            ".config/scw/",
            "rm -rf",
        ] {
            assert!(
                !script
                    .lines()
                    .filter(|l| !l.trim_start().starts_with('#') && !l.contains("echo"))
                    .any(|l| l.contains(forbidden)),
                "{forbidden}"
            );
        }
    }
    assert!(uninstall.contains("kept configuration"));
    assert!(uninstall.contains("kept state"));
}

// --- design v2: catalog, service, budget, supervisor, resource ------------------------

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn v2_help_of_every_new_command_group_renders() {
    let s = Sandbox::new();
    let top = stdout(&s.run(&["--help"]));
    for command in ["catalog", "service", "budget", "supervisor", "resource"] {
        assert!(top.contains(command), "{command} missing from --help");
    }
    assert!(top.contains("--as-agent"));
    for (group, subcommands) in [
        (
            vec!["catalog"],
            vec![
                "list", "search", "show", "register", "import", "export", "validate", "remove",
            ],
        ),
        (
            vec!["service"],
            vec![
                "list", "estimate", "deploy", "status", "renew", "exec", "job", "upload",
                "download", "tunnel", "suspend", "resume", "destroy",
            ],
        ),
        (
            vec!["service", "job"],
            vec!["start", "status", "logs", "cancel", "remove", "list"],
        ),
        (
            vec!["budget"],
            vec![
                "status",
                "list",
                "set",
                "remove",
                "forecast",
                "notifications",
                "audit",
            ],
        ),
        (vec!["supervisor"], vec!["run", "once", "status", "install"]),
        (
            vec!["resource"],
            vec!["discover", "describe", "list", "manage"],
        ),
        (
            vec!["artifact"],
            vec!["build", "capture-service", "restore"],
        ),
    ] {
        let mut args = group.clone();
        args.push("--help");
        let out = s.run(&args);
        assert!(out.status.success(), "{group:?}");
        let text = stdout(&out);
        for sub in &subcommands {
            assert!(text.contains(sub), "{group:?}: {sub} missing");
            // Every subcommand has its own help.
            let mut args = group.clone();
            args.extend([*sub, "--help"]);
            assert!(s.run(&args).status.success(), "{args:?}");
        }
    }
    // Effects are labelled where they matter.
    let service = stdout(&s.run(&["service", "--help"]));
    assert!(service.contains("BILLABLE") && service.contains("DESTRUCTIVE"));
    let destroy = stdout(&s.run(&["service", "destroy", "--help"]));
    assert!(destroy.contains("--delete-retained"));
    assert!(destroy.contains("DESTRUCTIVE for retained data"));
    let exec = stdout(&s.run(&["service", "exec", "--help"]));
    for flag in [
        "--sudo",
        "--timeout",
        "--cwd",
        "--env",
        "--secret-env",
        "--script",
    ] {
        assert!(exec.contains(flag), "{flag}");
    }
    assert!(exec.contains("REFERENCE"));
    let logs = stdout(&s.run(&["service", "job", "logs", "--help"]));
    for flag in ["--offset", "--max-bytes", "--follow"] {
        assert!(logs.contains(flag), "{flag}");
    }
    // The existing `agent` and `skills` commands keep their own --agent.
    assert!(stdout(&s.run(&["agent", "install", "--help"])).contains("--agent"));
    assert!(stdout(&s.run(&["skills", "install", "--help"])).contains("--agent"));
}

#[test]
fn v2_argument_errors_exit_2_and_are_json_under_json() {
    let s = Sandbox::new();
    for args in [
        // Refused by the argument parser.
        vec!["--json", "catalog", "list", "--kind", "volume"],
        vec!["--json", "catalog", "remove", "web-demo"],
        vec![
            "--json", "service", "estimate", "web-demo", "--hours", "many",
        ],
        vec!["--json", "service", "list", "--state", "sleeping"],
        vec!["--json", "service", "tunnel", "i"],
        vec!["--json", "service", "tunnel", "i", "--remote-port", "70000"],
        vec!["--json", "service", "job", "start", "i", "--", "true"],
        vec!["--json", "supervisor", "run", "--interval", "1"],
        vec!["--json", "budget", "audit", "--limit", "-3"],
        vec!["--json", "resource", "manage"],
        vec!["--json", "service", "frobnicate"],
        // Refused before any configuration is read.
        vec!["--json", "service", "exec", "i"],
        vec![
            "--json", "service", "exec", "i", "--script", "x.sh", "--", "true",
        ],
        vec![
            "--json", "service", "exec", "i", "--env", "NOVALUE", "--", "true",
        ],
        vec![
            "--json",
            "service",
            "upload",
            "i",
            "a",
            "/b",
            "--mode",
            "rw-r--r--",
        ],
        vec![
            "--json",
            "resource",
            "manage",
            "instance_server_list",
            "zone",
        ],
        vec!["--json", "--as-agent", "not a name", "service", "list"],
    ] {
        let (code, v) = s.json(&args);
        assert_eq!(code, 2, "{args:?}: {v}");
        assert_eq!(v["error"]["kind"], "usage", "{args:?}");
        assert_eq!(v["exit_code"], 2, "{args:?}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(!message.is_empty(), "{args:?}");
        assert!(
            !message.contains("configuration file"),
            "{args:?} was refused for its arguments, not for the missing configuration: {message}"
        );
    }
    // Without --json the same errors exit 2 with text on stderr.
    let out = s.run(&["service", "estimate"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stdout(&out).is_empty());
    assert!(stderr(&out).contains("Usage:"));
    // Help is not an error, with or without --json.
    assert!(s.run(&["--json", "service", "--help"]).status.success());
}

#[test]
fn v2_inv_5_a_literal_secret_on_the_command_line_is_refused_and_not_echoed() {
    let s = Sandbox::new();
    for args in [
        vec![
            "--json",
            "service",
            "exec",
            "i",
            "--secret-env",
            "TOKEN=tok-literal-SECRET-7",
            "--",
            "env",
        ],
        vec![
            "--json",
            "service",
            "job",
            "start",
            "i",
            "--name",
            "j",
            "--secret-env",
            "TOKEN=tok-literal-SECRET-7",
            "--",
            "env",
        ],
    ] {
        let out = s.run(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let text = stdout(&out);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("secret reference")
        );
        assert!(!text.contains("tok-literal-SECRET-7"));
        assert!(!stderr(&out).contains("tok-literal-SECRET-7"));
    }
    // A reference passes the argument check; what stops this call is the
    // missing configuration.
    let (code, v) = s.json(&[
        "--json",
        "service",
        "exec",
        "i",
        "--secret-env",
        "TOKEN=file:token",
        "--",
        "env",
    ]);
    assert_eq!(code, 2);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("configuration file")
    );
}

fn catalog_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog")
}

#[test]
fn v2_every_shipped_catalog_manifest_validates_and_imports() {
    let s = configured();
    let mut manifests: Vec<PathBuf> = std::fs::read_dir(catalog_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    manifests.sort();
    assert!(manifests.len() >= 11, "{manifests:?}");
    // Hardware and applications first: a service refers to them.
    let rank = |p: &PathBuf| {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        ["hardware-", "application-", "budget-", "service-"]
            .iter()
            .position(|prefix| name.starts_with(prefix))
            .unwrap_or_else(|| panic!("unexpected file {name}"))
    };
    manifests.sort_by_key(rank);
    for manifest in &manifests {
        let path = manifest.to_str().unwrap();
        let (code, report) = s.json(&["--json", "catalog", "validate", path]);
        assert_eq!(code, 0, "{path}: {report}");
        assert_eq!(report["would"], "created", "{path}");
        // Validation stores nothing.
        let (_, list) = s.json(&["--json", "catalog", "list", "--kind", "hardware"]);
        if rank(manifest) == 0 {
            assert!(
                !list
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["name"] == report["name"]),
                "{path} was stored by validate"
            );
        }
        let (code, registered) = s.json(&["--json", "catalog", "register", path]);
        assert_eq!(code, 0, "{path}: {registered}");
        assert_eq!(registered["result"]["outcome"], "created", "{path}");
    }
    // Importing the same directory again changes nothing.
    let (code, imported) = s.json(&[
        "--json",
        "catalog",
        "import",
        catalog_dir().to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{imported}");
    let outcomes = imported["result"].as_array().unwrap();
    assert_eq!(outcomes.len(), manifests.len());
    assert!(
        outcomes.iter().all(|o| o["outcome"] == "unchanged"),
        "{imported}"
    );

    // List, search and show read what was registered.
    let (_, services) = s.json(&["--json", "catalog", "list", "--kind", "service"]);
    let names: Vec<&str> = services
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "anbox-appliance",
            "anbox-hello",
            "inference-gemma",
            "inference-gemma-cpu",
            "k8s-nginx",
            "qwen36-gpu",
            "smollm2-cpu",
            "web-demo"
        ]
    );
    let (_, found) = s.json(&["--json", "catalog", "search", "web", "--tag", "demo"]);
    assert!(
        found
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "web-demo")
    );
    let (code, shown) = s.json(&["--json", "catalog", "show", "web-demo"]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown["kind"], "service");
    assert_eq!(shown["entity"]["hardware"], "cpu-small");
    let (code, hardware) = s.json(&[
        "--json",
        "catalog",
        "show",
        "cpu-small",
        "--kind",
        "hardware",
    ]);
    assert_eq!(code, 0, "{hardware}");
    // Human output is a table.
    let table = stdout(&s.run(&["catalog", "list", "--kind", "service"]));
    assert!(table.lines().next().unwrap().starts_with("KIND"), "{table}");
    assert!(table.contains("web-demo"));

    // Export writes one file per entity and never overwrites.
    let export = s.path("export");
    let (code, exported) = s.json(&["--json", "catalog", "export", export.to_str().unwrap()]);
    assert_eq!(code, 0, "{exported}");
    assert_eq!(exported["files"].as_array().unwrap().len(), manifests.len());
    let (code, again) = s.json(&["--json", "catalog", "export", export.to_str().unwrap()]);
    assert_ne!(code, 0, "{again}");

    // Something still refers to the hardware: refused. Then in order.
    let (code, v) = s.json(&[
        "--json",
        "catalog",
        "remove",
        "cpu-small",
        "--kind",
        "hardware",
    ]);
    assert_eq!(code, 6, "{v}");
    assert_eq!(v["error"]["kind"], "policy_refused");
    let (code, v) = s.json(&[
        "--json", "catalog", "remove", "web-demo", "--kind", "service",
    ]);
    assert_eq!(code, 0, "{v}");

    // Nothing above called a mutating upstream tool.
    for call in upstream_calls(&s) {
        if let Some(tool) = call["tool"].as_str() {
            assert!(tool.ends_with("_list") || tool.ends_with("_get"), "{tool}");
        }
    }
}

#[test]
fn v2_read_only_service_budget_supervisor_and_resource_commands_never_mutate() {
    let s = configured();
    let (code, v) = s.json(&[
        "--json",
        "catalog",
        "import",
        catalog_dir().to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{v}");

    let (code, estimate) = s.json(&[
        "--json", "service", "estimate", "web-demo", "--hours", "2.5",
    ]);
    assert_eq!(code, 0, "{estimate}");
    assert_eq!(estimate["service"], "web-demo");
    assert_eq!(estimate["candidates"][0]["commercial_type"], "PLAY2-PICO");
    let human = s.run(&["service", "estimate", "web-demo"]);
    assert!(human.status.success());
    assert!(stdout(&human).starts_with("ESTIMATE for web-demo@1.0.0"));

    for args in [
        vec!["--json", "service", "list"],
        vec!["--json", "service", "list", "--state", "ready", "--all"],
        vec!["--json", "service", "status"],
        vec!["--json", "budget", "list"],
        vec!["--json", "budget", "status"],
        vec!["--json", "budget", "forecast"],
        vec![
            "--json",
            "budget",
            "forecast",
            "--scope",
            "service:web-demo",
        ],
        vec!["--json", "budget", "notifications", "--since-hours", "24"],
        vec![
            "--json", "budget", "audit", "--limit", "5", "--action", "catalog.",
        ],
        vec!["--json", "supervisor", "status"],
        vec!["--json", "supervisor", "once", "--dry-run"],
        vec!["--json", "resource", "discover"],
        vec!["--json", "resource", "discover", "--namespace", "instance"],
        vec!["--json", "--as-agent", "claude", "service", "list"],
    ] {
        let (code, v) = s.json(&args);
        assert_eq!(code, 0, "{args:?}: {v}");
    }
    // The shipped budget was imported with the catalog.
    let (_, budgets) = s.json(&["--json", "budget", "list"]);
    assert_eq!(budgets[0]["scope"], "project");
    let (_, status) = s.json(&["--json", "budget", "status"]);
    assert_eq!(status["policies"].as_array().unwrap().len(), 1);
    assert!(status["supervisor"].is_object(), "{status}");
    // Human mode says what a budget is and is not, on stderr.
    let human = s.run(&["budget", "status"]);
    assert!(human.status.success());
    assert!(stderr(&human).contains("control loop, not a guarantee"));

    // An unknown instance or scope is a usage error from the application.
    for args in [
        vec!["--json", "service", "status", "no-such-instance"],
        vec!["--json", "service", "destroy", "no-such-instance"],
        vec!["--json", "budget", "remove", "planet"],
        vec!["--json", "service", "estimate", "no-such-service"],
    ] {
        let (code, v) = s.json(&args);
        assert_eq!(code, 2, "{args:?}: {v}");
        assert_eq!(v["error"]["kind"], "usage", "{args:?}");
    }
    // A dry run of a delegated call validates and calls nothing upstream.
    let (code, v) = s.json(&[
        "--json",
        "resource",
        "manage",
        "no_such_upstream_tool",
        "--dry-run",
    ]);
    assert_ne!(code, 0, "{v}");

    for call in upstream_calls(&s) {
        if let Some(tool) = call["tool"].as_str() {
            assert!(
                tool.ends_with("_list") || tool.ends_with("_get"),
                "read-only command called {tool}"
            );
        }
    }
}

const UNIT: &str = "config/systemd/user/scaleway-client-supervisor.service";

#[test]
fn v2_supervisor_install_dry_run_prints_a_unit_and_writes_nothing() {
    let s = Sandbox::new();
    let out = s.run(&["supervisor", "install", "--dry-run", "--interval", "120"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let unit = stdout(&out);
    assert!(unit.contains("[Unit]") && unit.contains("[Service]") && unit.contains("[Install]"));
    assert!(unit.contains(&format!(
        "ExecStart=\"{BIN}\" supervisor run --interval 120\n"
    )));
    assert!(unit.contains("Restart=on-failure\n"));
    // XDG_STATE_HOME was set when the command ran: it is passed through.
    assert!(unit.contains(&format!(
        "Environment=\"XDG_STATE_HOME={}\"\n",
        s.path("state").display()
    )));
    // The commands are printed for the owner; nothing is run or written.
    let hint = stderr(&out);
    assert!(hint.contains("systemctl --user daemon-reload"));
    assert!(hint.contains("systemctl --user enable --now scaleway-client-supervisor.service"));
    assert!(!s.path("config").exists());
    assert!(!s.path(".config").exists());
    assert!(!s.path("state").exists());
    let (code, v) = s.json(&["--json", "supervisor", "install", "--dry-run"]);
    assert_eq!(code, 0);
    assert_eq!(v["action"], "dry-run");
    assert!(v["unit"].as_str().unwrap().contains("--interval 300"));
    assert!(!s.path("config").exists());
}

#[test]
fn v2_supervisor_install_is_idempotent_and_keeps_a_differing_unit() {
    let s = Sandbox::new();
    let (code, first) = s.json(&["--json", "supervisor", "install"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["action"], "written");
    assert_eq!(first["unit_path"], s.path(UNIT).display().to_string());
    assert_eq!(
        first["next"],
        serde_json::json!([
            "systemctl --user daemon-reload",
            "systemctl --user enable --now scaleway-client-supervisor.service"
        ])
    );
    let written = std::fs::read_to_string(s.path(UNIT)).unwrap();
    assert_eq!(written, first["unit"].as_str().unwrap());
    // Only the unit was written: no configuration, no state.
    assert!(!s.path("state").exists());
    assert!(!s.path("config/scaleway-client").exists());

    let (code, second) = s.json(&["--json", "supervisor", "install"]);
    assert_eq!(code, 0);
    assert_eq!(second["action"], "unchanged");
    assert_eq!(std::fs::read_to_string(s.path(UNIT)).unwrap(), written);

    // A unit that differs is never replaced without --force.
    let (code, refused) = s.json(&["--json", "supervisor", "install", "--interval", "60"]);
    assert_eq!(code, 2, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--force")
    );
    assert_eq!(std::fs::read_to_string(s.path(UNIT)).unwrap(), written);
    let (code, forced) = s.json(&[
        "--json",
        "supervisor",
        "install",
        "--interval",
        "60",
        "--force",
    ]);
    assert_eq!(code, 0, "{forced}");
    assert_eq!(forced["action"], "replaced");
    assert!(
        std::fs::read_to_string(s.path(UNIT))
            .unwrap()
            .contains("--interval 60")
    );
    let files: Vec<_> = std::fs::read_dir(s.path("config/systemd/user"))
        .unwrap()
        .map(|f| f.unwrap().file_name())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
}

#[test]
fn v2_install_script_is_posix_idempotent_and_installs_agents_only_on_request() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let install = std::fs::read_to_string(root.join("scripts/install.sh")).unwrap();
    assert!(install.starts_with("#!/bin/sh\n"));
    assert!(install.contains("set -eu"));
    assert!(!install.contains("sudo "));
    for flag in ["--agent", "--skills", "--help"] {
        assert!(install.contains(flag), "{flag}");
    }
    // The agent is registered only inside the branch the flag opens.
    assert!(install.contains("if [ -n \"$AGENT\" ]"));
    assert!(install.contains("agent install --agent \"$AGENT\""));
    // The script parses under sh, and --help changes nothing.
    let syntax = Command::new("/bin/sh")
        .arg("-n")
        .arg(root.join("scripts/install.sh"))
        .output()
        .unwrap();
    assert!(syntax.status.success(), "{}", stderr(&syntax));
    let home = tempfile::tempdir().unwrap();
    let help = Command::new("/bin/sh")
        .arg(root.join("scripts/install.sh"))
        .arg("--help")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(help.status.success(), "{}", stderr(&help));
    assert!(stdout(&help).contains("--agent"));
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    let bad = Command::new("/bin/sh")
        .arg(root.join("scripts/install.sh"))
        .arg("--no-such-flag")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn inference_snap_is_the_command_and_a_snap_name_is_enough_for_a_plan() {
    let s = configured();
    let key = s.path("id_ed25519");
    std::fs::write(&key, "not a real key").unwrap();
    let key = key.to_str().unwrap();

    // The documented snaps, with their ports.
    let (code, snaps) = s.json(&["--json", "inference-snap", "snaps"]);
    assert_eq!(code, 0, "{snaps}");
    let nano = snaps
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["snap"] == "nemotron-3-nano")
        .unwrap();
    assert_eq!(nano["api_port"], 8330);

    // HTTPS on port 443 by default; no key and no port to configure.
    let (code, plan) = s.json(&[
        "--json",
        "inference-snap",
        "build",
        "nemotron-3-nano",
        "--ssh-key",
        key,
        "--dry-run",
    ]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["appliance"], "nemotron-3-nano");
    assert_eq!(plan["recipe"], "inference-snap-appliance");
    assert_eq!(plan["public_endpoint"], "https://<instance address>:443/v1");
    assert_eq!(
        plan["secret_references"],
        serde_json::json!(["generated:inference-snap.nemotron-3-nano-build"])
    );

    // Plain HTTP is port 80.
    let (code, plan) = s.json(&[
        "--json",
        "inference-snap",
        "build",
        "smollm2",
        "--cpu",
        "--allow-plain-http",
        "--ssh-key",
        key,
        "--dry-run",
    ]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["public_endpoint"], "http://<instance address>:80/v1");
    assert_eq!(plan["image"], "ubuntu_noble");

    // The shipped manifest still works; the old command name is gone.
    let manifest = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../appliances/nemotron-3-nano.toml"
    );
    let (code, plan) = s.json(&[
        "--json",
        "inference-snap",
        "build",
        "--manifest",
        manifest,
        "--dry-run",
    ]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["appliance"], "nemotron");
    assert_ne!(s.run(&["inference", "list"]).status.code(), Some(0));
    assert_eq!(s.run(&["inference-snap", "build"]).status.code(), Some(2));
    // Nothing was registered or created by any of this.
    let (_, list) = s.json(&["--json", "inference-snap", "list"]);
    assert_eq!(list, serde_json::json!([]));
}

#[test]
fn estimates_file_is_shown_initialised_once_and_used_by_a_plan() {
    let s = configured();
    let (code, shown) = s.json(&["--json", "estimates"]);
    assert_eq!(code, 0, "{shown}");
    let file = shown["file"].as_str().unwrap().to_owned();
    assert!(file.ends_with("estimates.toml"), "{file}");
    assert_eq!(shown["exists"], false);
    assert!(!std::path::Path::new(&file).exists());
    // The shipped starting values are used without a file.
    let operations = shown["estimates"]["operation"].as_array().unwrap();
    assert!(
        operations
            .iter()
            .any(|o| o["operation"] == "inference-snap.build" && o["subject"] == "qwen3-6")
    );
    assert!(shown["note"].as_str().unwrap().contains("ESTIMATES"));

    // --init writes the file once and never overwrites an edited one.
    let (code, _) = s.json(&["--json", "estimates", "--init"]);
    assert_eq!(code, 0);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("[rates.L4-1-24G]") || text.contains("[rates.\"L4-1-24G\"]"),
        "{text}"
    );
    let edited = text.replace("duration_seconds = 1645", "duration_seconds = 999");
    assert_ne!(edited, text);
    std::fs::write(&file, &edited).unwrap();
    let (_, again) = s.json(&["--json", "estimates", "--init"]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
    assert_eq!(again["exists"], true);

    // A plan reads the edited figure: the file is the configuration.
    let key = s.path("id_ed25519");
    std::fs::write(&key, "not a real key").unwrap();
    let (code, plan) = s.json(&[
        "--json",
        "inference-snap",
        "build",
        "qwen3-6",
        "--type",
        "L4-1-24G",
        "--ssh-key",
        key.to_str().unwrap(),
        "--dry-run",
    ]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["estimate"]["duration_seconds"], 999);
    assert_eq!(plan["estimate"]["samples"], 1);
    assert!(plan["estimate"]["compute_cost_eur"].as_f64().unwrap() > 0.0);
    assert!(plan["estimate"]["storage_eur_per_day"].as_f64().unwrap() > 0.0);
}
