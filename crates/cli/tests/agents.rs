//! `agent install | status | uninstall` (design v2, section 10).
//!
//! The built binary runs with a private HOME, XDG_CONFIG_HOME and project
//! directory. Nothing here reads or writes the real home directory, and no
//! real agent is started: `claude` is a recording shell script.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_scaleway-client");
const SKILL_COUNT: usize = 15;

struct Sandbox {
    dir: tempfile::TempDir,
    env: Vec<(String, PathBuf)>,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["home", "proj", "bin"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        Self {
            dir,
            env: Vec::new(),
        }
    }
    fn with_env(mut self, key: &str, value: PathBuf) -> Self {
        self.env.push((key.to_owned(), value));
        self
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }
    fn home(&self, p: &str) -> PathBuf {
        self.path("home").join(p)
    }
    fn proj(&self, p: &str) -> PathBuf {
        self.path("proj").join(p)
    }
    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("state"))
            .current_dir(self.path("proj"))
            .stdin(std::process::Stdio::null());
        for (k, v) in &self.env {
            command.env(k, v);
        }
        command.output().unwrap()
    }
    fn json(&self, args: &[&str]) -> (i32, Value) {
        let mut full = vec!["--json", "agent"];
        full.extend_from_slice(args);
        let out = self.run(&full);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let v = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!(
                "not JSON ({e}): {text}\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap(), v)
    }
    fn ok(&self, args: &[&str]) -> Value {
        let (code, v) = self.json(args);
        assert_eq!(code, 0, "{args:?}: {v}");
        v
    }
    /// Every file and directory under the sandbox, sorted.
    fn tree(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                out.push(path.strip_prefix(root).unwrap().display().to_string());
                if path.is_dir() {
                    walk(&path, root, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(self.dir.path(), self.dir.path(), &mut out);
        out.sort();
        out
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Backups of `file`, next to it.
fn backups(file: &Path) -> Vec<PathBuf> {
    let prefix = format!("{}.bak-", file.file_name().unwrap().to_string_lossy());
    let mut found: Vec<PathBuf> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .collect();
    found.sort();
    found
}

fn skills_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// One agent, one scope, one file format.
struct Case<'a> {
    /// `--agent X [--scope project]`.
    select: &'a [&'a str],
    config: PathBuf,
    skills: PathBuf,
    /// The whole file when the agent had no configuration.
    fresh: String,
    /// An existing configuration with unrelated servers and settings.
    original: &'a str,
    /// `original` after the install: the same bytes plus our entry.
    installed: String,
    /// Something that is not valid in this format.
    broken: &'a str,
}

fn args<'a>(verb: &'a str, case: &'a Case<'a>, extra: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec![verb];
    all.extend_from_slice(case.select);
    all.extend_from_slice(extra);
    all
}

/// The contract every file-based agent format has to meet.
fn check_file_agent(s: &Sandbox, case: &Case) {
    // 1. Fresh install: the documented file, the documented content.
    let v = s.ok(&args("install", case, &[]));
    assert_eq!(v["changed"], true, "{v}");
    assert_eq!(v["mcp"]["target"], case.config.display().to_string());
    assert_eq!(read(&case.config), case.fresh);
    assert!(
        backups(&case.config).is_empty(),
        "no backup of a file that did not exist"
    );
    assert_eq!(skills_in(&case.skills).len(), SKILL_COUNT);
    let v = s.ok(&args("uninstall", case, &[]));
    assert_eq!(v["changed"], true);
    assert!(skills_in(&case.skills).is_empty(), "our skills are gone");
    for file in backups(&case.config) {
        std::fs::remove_file(file).unwrap();
    }
    std::fs::remove_file(&case.config).unwrap();

    // 2. An existing configuration. `--dry-run` writes nothing at all.
    write(&case.config, case.original);
    #[cfg(unix)]
    chmod(&case.config, 0o600);
    let before = s.tree();
    let v = s.ok(&args("install", case, &["--dry-run"]));
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["changed"], false);
    assert!(
        v["mcp"]["action"].as_str().unwrap().starts_with("would "),
        "{v}"
    );
    assert!(
        v["mcp"]["detail"].as_str().unwrap().contains(BIN),
        "the exact entry is shown: {v}"
    );
    assert_eq!(v["skills"].as_array().unwrap().len(), SKILL_COUNT);
    assert!(
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["action"] == "would install")
    );
    assert_eq!(s.tree(), before, "--dry-run wrote something");
    assert_eq!(read(&case.config), case.original);

    // 3. The install keeps every other byte and backs the file up once.
    let v = s.ok(&args("install", case, &[]));
    assert_eq!(v["changed"], true);
    assert_eq!(v["mcp"]["action"], "added the entry");
    assert_eq!(read(&case.config), case.installed);
    let saved = backups(&case.config);
    assert_eq!(saved.len(), 1, "one backup on the first change");
    assert_eq!(read(&saved[0]), case.original, "the backup is the old file");
    assert_eq!(v["mcp"]["backup"], saved[0].display().to_string());
    #[cfg(unix)]
    {
        assert_eq!(mode(&case.config), 0o600, "file mode preserved");
        assert_eq!(mode(&saved[0]), 0o600, "backup is not more readable");
    }

    // 4. Idempotent: the second run changes nothing and says so.
    let before = s.tree();
    let v = s.ok(&args("install", case, &[]));
    assert_eq!(v["changed"], false);
    assert_eq!(v["summary"], "nothing to change");
    assert_eq!(v["mcp"]["action"], "unchanged");
    assert!(
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["action"] == "unchanged")
    );
    assert_eq!(s.tree(), before, "no new backup, no new file");

    // 5. Status.
    let v = s.ok(&args("status", case, &[]));
    let entry = &v.as_array().unwrap()[0];
    assert_eq!(entry["mcp"]["state"], "registered");
    assert_eq!(entry["mcp"]["command"], format!("{BIN} mcp serve"));
    assert_eq!(entry["skills"].as_array().unwrap().len(), SKILL_COUNT);
    assert!(
        entry["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["state"] == "up to date")
    );

    // 6. A skill the owner edited is reported and kept; so is a skill that
    //    is not ours.
    let edited = case.skills.join("budget-manager/SKILL.md");
    write(&edited, "edited by the owner");
    write(&case.skills.join("my-own/SKILL.md"), "mine");
    let v = s.ok(&args("install", case, &[]));
    let budget = v["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["skill"] == "budget-manager")
        .unwrap();
    assert_eq!(budget["state"], "differs");
    assert!(
        budget["action"]
            .as_str()
            .unwrap()
            .contains("not overwritten")
    );
    assert_eq!(v["changed"], false);
    assert_eq!(read(&edited), "edited by the owner");
    let v = s.ok(&args("status", case, &[]));
    let listed = v[0]["skills"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|x| x["skill"] == "budget-manager" && x["state"] == "differs")
    );
    assert!(
        !listed.iter().any(|x| x["skill"] == "my-own"),
        "foreign directories are not ours to report"
    );

    // 7. Uninstall removes our entry and our unmodified skills only.
    let v = s.ok(&args("uninstall", case, &[]));
    assert_eq!(v["changed"], true);
    assert_eq!(v["mcp"]["action"], "removed the entry");
    assert_eq!(
        read(&case.config),
        case.original,
        "back to the original bytes"
    );
    assert_eq!(backups(&case.config).len(), 2, "uninstall backs up too");
    assert_eq!(skills_in(&case.skills), ["budget-manager", "my-own"]);
    assert_eq!(read(&edited), "edited by the owner");
    assert_eq!(read(&case.skills.join("my-own/SKILL.md")), "mine");
    let v = s.ok(&args("uninstall", case, &[]));
    assert_eq!(v["changed"], false);
    assert_eq!(v["summary"], "nothing to remove");
    // `--force` is the only way to drop the edited one. Never the foreign.
    s.ok(&args("uninstall", case, &["--force"]));
    assert_eq!(skills_in(&case.skills), ["my-own"]);

    // 8. A configuration that does not parse is refused and left alone.
    write(&case.config, case.broken);
    let before = s.tree();
    for verb in ["install", "uninstall"] {
        let (code, v) = s.json(&args(verb, case, &[]));
        assert_eq!(code, 2, "{verb}: {v}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(message.contains("left untouched"), "{message}");
        assert!(message.contains("--config-path"), "{message}");
    }
    assert_eq!(read(&case.config), case.broken, "never truncated");
    assert_eq!(s.tree(), before, "nothing written next to a broken file");
    let v = s.ok(&args("status", case, &[]));
    assert!(
        v[0]["mcp"]["state"]
            .as_str()
            .unwrap()
            .starts_with("unparsable"),
        "{v}"
    );
}

const MCP_SERVERS_ORIGINAL: &str = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": {
      "command": "npx",
      "args": ["-y", "other-server"],
      "env": { "TOKEN_REF": "keyring:x" }
    }
  },
  "numbers": [1, 2.50, 1e3]
}
"#;

fn mcp_servers_fresh() -> String {
    format!(
        "{{\n  \"mcpServers\": {{\n    \"scaleway-client\": {{\n      \"command\": \"{BIN}\",\n      \"args\": [\"mcp\", \"serve\"]\n    }}\n  }}\n}}\n"
    )
}

fn mcp_servers_installed() -> String {
    MCP_SERVERS_ORIGINAL.replace(
        "      \"env\": { \"TOKEN_REF\": \"keyring:x\" }\n    }\n",
        &format!(
            "      \"env\": {{ \"TOKEN_REF\": \"keyring:x\" }}\n    }},\n    \"scaleway-client\": {{\n      \"command\": \"{BIN}\",\n      \"args\": [\"mcp\", \"serve\"]\n    }}\n"
        ),
    )
}

#[test]
fn claude_project_scope_writes_dot_mcp_json() {
    let s = Sandbox::new();
    check_file_agent(
        &s,
        &Case {
            select: &["--agent", "claude", "--scope", "project"],
            config: s.proj(".mcp.json"),
            skills: s.proj(".claude/skills"),
            fresh: mcp_servers_fresh(),
            original: MCP_SERVERS_ORIGINAL,
            installed: mcp_servers_installed(),
            broken: "{\"mcpServers\": {",
        },
    );
}

#[test]
fn antigravity_user_and_project_scope_write_mcp_config_json() {
    let s = Sandbox::new();
    check_file_agent(
        &s,
        &Case {
            select: &["--agent", "antigravity"],
            config: s.home(".gemini/config/mcp_config.json"),
            skills: s.home(".gemini/config/skills"),
            fresh: mcp_servers_fresh(),
            original: MCP_SERVERS_ORIGINAL,
            installed: mcp_servers_installed(),
            broken: "{\"mcpServers\": [}",
        },
    );
    check_file_agent(
        &s,
        &Case {
            select: &["--agent", "antigravity", "--scope", "project"],
            config: s.proj(".agents/mcp_config.json"),
            skills: s.proj(".agents/skills"),
            fresh: mcp_servers_fresh(),
            original: MCP_SERVERS_ORIGINAL,
            installed: mcp_servers_installed(),
            // JSON with a comment is not JSON for this agent.
            broken: "{\n  // comment\n  \"mcpServers\": {}\n}\n",
        },
    );
}

#[test]
fn antigravity_empty_config_file_is_filled_not_refused() {
    // The Antigravity CLI creates a zero-byte mcp_config.json.
    let s = Sandbox::new();
    let config = s.home(".gemini/config/mcp_config.json");
    write(&config, "");
    let v = s.ok(&["install", "--agent", "antigravity", "--skills", "none"]);
    assert_eq!(v["changed"], true);
    assert_eq!(read(&config), mcp_servers_fresh());
    assert_eq!(backups(&config).len(), 1);
    assert!(v["skills"].as_array().unwrap().is_empty());
    assert!(!s.home(".gemini/config/skills").exists());
}

const CODEX_ORIGINAL: &str = r#"model = "some-model"   # keep this comment
sandbox_mode = "workspace-write"

[projects."/home/someone/work"]
trust_level = "trusted"

[mcp_servers.other]
command = "other-server"
args = ["--stdio"]

[mcp_servers.other.env]
TOKEN_REF = "keyring:x"

[tui]
theme = "dark"
"#;

fn codex_entry() -> String {
    format!("[mcp_servers.scaleway-client]\ncommand = \"{BIN}\"\nargs = [\"mcp\", \"serve\"]\n")
}

fn codex_installed() -> String {
    CODEX_ORIGINAL.replace("\n[tui]\n", &format!("\n{}\n[tui]\n", codex_entry()))
}

#[test]
fn codex_user_scope_writes_config_toml() {
    let s = Sandbox::new();
    check_file_agent(
        &s,
        &Case {
            select: &["--agent", "codex"],
            config: s.home(".codex/config.toml"),
            skills: s.home(".agents/skills"),
            fresh: codex_entry(),
            original: CODEX_ORIGINAL,
            installed: codex_installed(),
            broken: "model = \n[mcp_servers",
        },
    );
}

#[test]
fn codex_project_scope_and_codex_home() {
    let s = Sandbox::new();
    check_file_agent(
        &s,
        &Case {
            select: &["--agent", "codex", "--scope", "project"],
            config: s.proj(".codex/config.toml"),
            skills: s.proj(".agents/skills"),
            fresh: codex_entry(),
            original: CODEX_ORIGINAL,
            installed: codex_installed(),
            broken: "[[[",
        },
    );
    let v = s.ok(&["status", "--agent", "codex", "--scope", "project"]);
    assert!(
        v[0]["notes"][0]
            .as_str()
            .unwrap()
            .contains("trusted projects")
    );

    // CODEX_HOME moves the user configuration.
    let elsewhere = s.path("codex-home");
    std::fs::create_dir(&elsewhere).unwrap();
    let s = s.with_env("CODEX_HOME", elsewhere.clone());
    let v = s.ok(&["install", "--agent", "codex", "--skills", "none"]);
    assert_eq!(
        v["mcp"]["target"],
        elsewhere.join("config.toml").display().to_string()
    );
    assert_eq!(read(&elsewhere.join("config.toml")), codex_entry());
    assert!(!s.home(".codex").exists());
}

const OPENCODE_ORIGINAL: &str = r#"{
  // my OpenCode settings
  "$schema": "https://opencode.ai/config.json",
  "theme": "dark",
  "mcp": {
    "servers": {
      "docs": {
        "type": "remote",
        "url": "https://example.com/mcp", /* trailing comma next */
      },
    },
  },
}
"#;

fn opencode_fresh() -> String {
    format!(
        "{{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": {{\n    \"servers\": {{\n      \"scaleway-client\": {{\n        \"type\": \"local\",\n        \"command\": [\"{BIN}\", \"mcp\", \"serve\"]\n      }}\n    }}\n  }}\n}}\n"
    )
}

fn opencode_installed() -> String {
    OPENCODE_ORIGINAL.replace(
        "/* trailing comma next */\n      },\n",
        &format!(
            "/* trailing comma next */\n      }},\n      \"scaleway-client\": {{\n        \"type\": \"local\",\n        \"command\": [\"{BIN}\", \"mcp\", \"serve\"]\n      }},\n"
        ),
    )
}

#[test]
fn opencode_user_scope_edits_jsonc_and_keeps_comments() {
    let s = Sandbox::new();
    let xdg = s.path("xdg");
    let s = s.with_env("XDG_CONFIG_HOME", xdg.clone());
    // No file yet: `opencode.json` is created with the documented schema.
    let v = s.ok(&["install", "--agent", "opencode", "--skills", "none"]);
    assert_eq!(
        v["mcp"]["target"],
        xdg.join("opencode/opencode.json").display().to_string()
    );
    assert_eq!(read(&xdg.join("opencode/opencode.json")), opencode_fresh());
    std::fs::remove_file(xdg.join("opencode/opencode.json")).unwrap();

    // A `.jsonc` file with comments and trailing commas, named explicitly.
    check_file_agent(
        &s,
        &Case {
            select: &[
                "--agent",
                "opencode",
                "--config-path",
                xdg.join("opencode/opencode.jsonc").to_str().unwrap(),
            ],
            config: xdg.join("opencode/opencode.jsonc"),
            skills: xdg.join("opencode/skills"),
            fresh: opencode_fresh(),
            original: OPENCODE_ORIGINAL,
            installed: opencode_installed(),
            broken: "{ \"mcp\": { \"servers\": ",
        },
    );
    // An existing `opencode.jsonc` is the file that gets edited by default.
    write(&xdg.join("opencode/opencode.jsonc"), OPENCODE_ORIGINAL);
    let v = s.ok(&["install", "--agent", "opencode", "--skills", "none"]);
    assert_eq!(
        v["mcp"]["target"],
        xdg.join("opencode/opencode.jsonc").display().to_string(),
        "the existing .jsonc is chosen without --config-path"
    );
    assert_eq!(
        read(&xdg.join("opencode/opencode.jsonc")),
        opencode_installed()
    );

    // Both files: the documentation does not say which wins. Refuse.
    write(&xdg.join("opencode/opencode.json"), "{}");
    let (code, v) = s.json(&["install", "--agent", "opencode"]);
    assert_eq!(code, 2);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--config-path")
    );
}

#[test]
fn opencode_project_scope_and_home_default_and_v1_refusal() {
    let s = Sandbox::new();
    check_file_agent(
        &s,
        &Case {
            select: &["--agent", "opencode", "--scope", "project"],
            config: s.proj("opencode.json"),
            skills: s.proj(".opencode/skills"),
            fresh: opencode_fresh(),
            original: OPENCODE_ORIGINAL,
            installed: opencode_installed(),
            broken: "not json",
        },
    );
    // Without XDG_CONFIG_HOME the documented default is ~/.config/opencode.
    let v = s.ok(&["install", "--agent", "opencode", "--skills", "none"]);
    assert_eq!(
        v["mcp"]["target"],
        s.home(".config/opencode/opencode.json")
            .display()
            .to_string()
    );

    // A V1 file (servers directly under `mcp`) is not edited: only the V2
    // layout is verified.
    let v1 = "{\"mcp\": {\"old\": {\"type\": \"local\", \"command\": [\"x\"], \"enabled\": true}}}";
    write(&s.proj("opencode.json"), v1);
    let (code, v) = s.json(&[
        "install", "--agent", "opencode", "--scope", "project", "--skills", "none",
    ]);
    assert_eq!(code, 2);
    assert!(v["error"]["message"].as_str().unwrap().contains("V1"));
    assert_eq!(read(&s.proj("opencode.json")), v1);
}

/// A stand-in for the `claude` CLI: it records its arguments and keeps the
/// user-scope servers in `~/.claude.json`, like the real one.
#[cfg(unix)]
fn fake_claude(s: &Sandbox) -> PathBuf {
    let script = r#"#!/bin/sh
echo "$*" >> "$HOME/claude-calls.log"
if [ "$1 $2" = "mcp add" ]; then
  printf '{"numStartups": 3, "mcpServers": {"scaleway-client": {"type": "stdio", "command": "%s", "args": ["mcp", "serve"], "env": {}}}}' "$7" > "$HOME/.claude.json"
elif [ "$1 $2" = "mcp remove" ]; then
  printf '{"numStartups": 3, "mcpServers": {}}' > "$HOME/.claude.json"
fi
"#;
    let path = s.path("bin/claude");
    std::fs::write(&path, script).unwrap();
    chmod(&path, 0o755);
    s.home("claude-calls.log")
}

#[cfg(unix)]
#[test]
fn claude_user_scope_runs_the_documented_claude_mcp_add() {
    let s = Sandbox::new();
    let log = fake_claude(&s);

    // Dry run: the exact command is shown and nothing runs.
    let v = s.ok(&["install", "--agent", "claude", "--dry-run"]);
    assert_eq!(
        v["mcp"]["detail"],
        format!(
            "{} mcp add --scope user scaleway-client -- {BIN} mcp serve",
            s.path("bin/claude").display()
        )
    );
    assert!(!log.exists(), "--dry-run ran claude");
    assert!(!s.home(".claude").exists());

    let v = s.ok(&["install", "--agent", "claude"]);
    assert_eq!(v["changed"], true);
    assert_eq!(
        read(&log),
        format!("mcp add --scope user scaleway-client -- {BIN} mcp serve\n")
    );
    assert_eq!(skills_in(&s.home(".claude/skills")).len(), SKILL_COUNT);
    assert!(
        !s.proj(".mcp.json").exists(),
        "no project file at user scope"
    );
    assert!(
        backups(&s.home(".claude.json")).is_empty(),
        "~/.claude.json belongs to Claude Code: read only"
    );

    // Second run: no command, no change.
    let v = s.ok(&["install", "--agent", "claude"]);
    assert_eq!(v["changed"], false);
    assert_eq!(v["summary"], "nothing to change");
    assert_eq!(read(&log).lines().count(), 1);

    let v = s.ok(&["status", "--agent", "claude", "--scope", "user"]);
    assert_eq!(v[0]["mcp"]["state"], "registered");
    assert_eq!(v[0]["mcp"]["command"], format!("{BIN} mcp serve"));
    assert_eq!(v[0]["skills"].as_array().unwrap().len(), SKILL_COUNT);

    // Another binary: remove, then add again.
    let other = s.path("bin/other-binary");
    std::fs::write(&other, "x").unwrap();
    let v = s.ok(&[
        "install",
        "--agent",
        "claude",
        "--skills",
        "none",
        "--binary",
        other.to_str().unwrap(),
    ]);
    assert_eq!(v["changed"], true);
    let calls = read(&log);
    assert!(calls.contains("mcp remove scaleway-client --scope user\n"));
    assert!(calls.ends_with(&format!(
        "mcp add --scope user scaleway-client -- {} mcp serve\n",
        other.display()
    )));

    let v = s.ok(&["uninstall", "--agent", "claude"]);
    assert_eq!(v["changed"], true);
    assert!(read(&log).ends_with("mcp remove scaleway-client --scope user\n"));
    assert!(skills_in(&s.home(".claude/skills")).is_empty());
    let v = s.ok(&["status", "--agent", "claude", "--scope", "user"]);
    assert_eq!(v[0]["mcp"]["state"], "absent");
}

#[test]
fn claude_user_scope_without_claude_falls_back_to_project_scope_and_says_so() {
    let s = Sandbox::new();
    let v = s.ok(&["install", "--agent", "claude", "--skills", "cloud-finops"]);
    assert_eq!(
        v["mcp"]["target"],
        s.proj(".mcp.json").display().to_string()
    );
    assert_eq!(read(&s.proj(".mcp.json")), mcp_servers_fresh());
    let note = v["notes"][0].as_str().unwrap();
    assert!(note.contains("`claude` is not on PATH"), "{note}");
    assert!(note.contains("claude mcp add --scope user"), "{note}");
    // Skills stay where the user asked: user scope.
    assert_eq!(skills_in(&s.home(".claude/skills")), ["cloud-finops"]);
    assert!(
        !s.home(".claude.json").exists(),
        "never written by this tool"
    );
}

#[test]
fn generic_prints_a_snippet_and_copies_skills_only_to_an_explicit_directory() {
    let s = Sandbox::new();
    let before = s.tree();
    let v = s.ok(&["install", "--agent", "generic"]);
    assert_eq!(
        v["snippet"],
        serde_json::json!({
            "mcpServers": {"scaleway-client": {"command": BIN, "args": ["mcp", "serve"]}}
        })
    );
    assert_eq!(v["changed"], false);
    assert!(
        v["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("--skills-dir"))
    );
    assert_eq!(s.tree(), before, "generic writes nothing by default");

    // Text mode: the snippet can be pasted as it is.
    let out = s.run(&["agent", "install", "--agent", "generic"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let snippet = text
        .split_once("Paste this into the agent's MCP configuration:\n")
        .unwrap()
        .1;
    assert_eq!(snippet, mcp_servers_fresh());

    // Explicit targets: both are used, in the generic format.
    let dir = s.path("anywhere/skills");
    let file = s.path("anywhere/mcp.json");
    let v = s.ok(&[
        "install",
        "--agent",
        "generic",
        "--skills",
        "troubleshooting,service-catalog",
        "--skills-dir",
        dir.to_str().unwrap(),
        "--config-path",
        file.to_str().unwrap(),
    ]);
    assert_eq!(v["changed"], true);
    assert_eq!(skills_in(&dir), ["service-catalog", "troubleshooting"]);
    assert_eq!(read(&file), mcp_servers_fresh());
    assert!(
        read(&dir.join("troubleshooting/SKILL.md")).starts_with("---\nname: troubleshooting\n")
    );
}

#[test]
fn skills_selection_force_and_binary_checks() {
    let s = Sandbox::new();
    let base = ["install", "--agent", "antigravity"];
    let skills = s.home(".gemini/config/skills");

    // Unknown skill, unknown agent, missing binary: usage errors, no write.
    let before = s.tree();
    for bad in [
        vec!["--skills", "nope"],
        vec!["--binary", "no/such/binary"],
        vec!["--binary", "/no/such/binary"],
    ] {
        let mut a = base.to_vec();
        a.extend(bad);
        assert_eq!(s.json(&a).0, 2, "{a:?}");
    }
    assert_eq!(s.json(&["install", "--agent", "cursor"]).0, 2);
    assert_eq!(s.tree(), before);

    // A named list installs only what was named.
    let mut a = base.to_vec();
    a.extend(["--skills", "service-consumer,budget-manager"]);
    s.ok(&a);
    assert_eq!(skills_in(&skills), ["budget-manager", "service-consumer"]);

    // A directory that exists but was not installed by this tool is never
    // overwritten, even when it has the same name.
    write(
        &skills.join("troubleshooting/SKILL.md"),
        "someone else's skill",
    );
    let v = s.ok(&base);
    let t = v["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["skill"] == "troubleshooting")
        .unwrap();
    assert_eq!(t["state"], "differs");
    assert_eq!(
        read(&skills.join("troubleshooting/SKILL.md")),
        "someone else's skill"
    );

    // --force overwrites it, after a backup of the old text.
    let mut a = base.to_vec();
    a.push("--force");
    let v = s.ok(&a);
    let t = v["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["skill"] == "troubleshooting")
        .unwrap();
    assert_eq!(t["action"], "overwritten");
    assert!(
        read(&skills.join("troubleshooting/SKILL.md")).starts_with("---\nname: troubleshooting\n")
    );
    let saved = backups(&skills.join("troubleshooting/SKILL.md"));
    assert_eq!(saved.len(), 1);
    assert_eq!(read(&saved[0]), "someone else's skill");

    // An entry under our name that is not ours is reported, not replaced.
    let config = s.home(".gemini/config/mcp_config.json");
    let custom = "{\"mcpServers\": {\"scaleway-client\": {\"command\": \"/opt/wrapper\", \"args\": [\"mcp\", \"serve\"], \"env\": {\"A\": \"b\"}}}}";
    write(&config, custom);
    let v = s.ok(&base);
    assert_eq!(v["mcp"]["state"], "differs");
    assert_eq!(read(&config), custom);
    let v = s.ok(&["uninstall", "--agent", "antigravity"]);
    assert_eq!(v["mcp"]["action"], "differs; kept (use --force)");
    assert_eq!(read(&config), custom);
}

#[test]
fn status_lists_every_agent_and_scope_and_writes_nothing() {
    let s = Sandbox::new();
    let before = s.tree();
    let v = s.ok(&["status"]);
    let rows = v.as_array().unwrap();
    let seen: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{}/{}",
                r["agent"].as_str().unwrap(),
                r["scope"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            "claude/user",
            "claude/project",
            "codex/user",
            "codex/project",
            "opencode/user",
            "opencode/project",
            "antigravity/user",
            "antigravity/project"
        ]
    );
    for row in rows {
        assert_eq!(row["skills_shipped"], SKILL_COUNT);
        assert!(row["skills"].as_array().unwrap().is_empty());
        let state = row["mcp"]["state"].as_str().unwrap();
        assert!(state == "absent" || state.starts_with("unknown"), "{row}");
    }
    assert_eq!(s.tree(), before, "status is read only");

    // The text view names the file and the state.
    s.ok(&[
        "install",
        "--agent",
        "codex",
        "--skills",
        "resource-manager",
    ]);
    let out = s.run(&["agent", "status", "--agent", "codex", "--scope", "user"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("state: registered"), "{text}");
    assert!(text.contains(".codex/config.toml"), "{text}");
    assert!(text.contains("skill: resource-manager"), "{text}");
    assert!(text.contains("state: up to date"), "{text}");
}

#[test]
fn agent_commands_need_no_configuration_and_appear_in_help() {
    let s = Sandbox::new();
    let help = String::from_utf8_lossy(&s.run(&["--help"]).stdout).into_owned();
    assert!(help.contains("agent"), "{help}");
    let help = String::from_utf8_lossy(&s.run(&["agent", "install", "--help"]).stdout).into_owned();
    for flag in [
        "--agent",
        "--scope",
        "--skills",
        "--config-path",
        "--skills-dir",
        "--binary",
        "--dry-run",
        "--force",
    ] {
        assert!(help.contains(flag), "{flag} missing from help");
    }
    // The older command still works the same way.
    let out = s.run(&["--json", "skills", "install", "cloud-finops"]);
    assert!(out.status.success());
    assert!(s.home(".claude/skills/cloud-finops/SKILL.md").exists());
    assert!(
        !s.home(".claude/skills/cloud-finops/.scaleway-client-skill.json")
            .exists(),
        "`skills install` is unchanged: no marker"
    );
    // ... and `agent install` leaves that unmarked copy alone.
    let v = s.ok(&[
        "install",
        "--agent",
        "claude",
        "--scope",
        "project",
        "--skills-dir",
        s.home(".claude/skills").to_str().unwrap(),
        "--skills",
        "cloud-finops",
    ]);
    assert_eq!(
        v["skills"][0]["state"],
        "identical (not installed by `agent install`)"
    );
    assert_eq!(v["skills"][0]["action"], "unchanged");
}
