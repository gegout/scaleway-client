//! Agent skills (SKILL-01..03). Skills ship inside the binary and are
//! copied into an agent directory only on request. An existing skill is
//! never overwritten. `agent install` (agents.rs) is the fuller command: it
//! knows each agent's documented skills directory and registers the MCP
//! server too.

use scwc_application::error::{AppError, AppResult};
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SKILLS: &[(&str, &str)] = &[
    (
        "scaleway-discovery",
        include_str!("../../../skills/scaleway-discovery/SKILL.md"),
    ),
    (
        "service-catalog",
        include_str!("../../../skills/service-catalog/SKILL.md"),
    ),
    (
        "service-consumer",
        include_str!("../../../skills/service-consumer/SKILL.md"),
    ),
    (
        "application-runner",
        include_str!("../../../skills/application-runner/SKILL.md"),
    ),
    (
        "artifact-builder",
        include_str!("../../../skills/artifact-builder/SKILL.md"),
    ),
    (
        "resource-manager",
        include_str!("../../../skills/resource-manager/SKILL.md"),
    ),
    (
        "environment-builder",
        include_str!("../../../skills/environment-builder/SKILL.md"),
    ),
    (
        "environment-deployer",
        include_str!("../../../skills/environment-deployer/SKILL.md"),
    ),
    (
        "inference-snap-deployer",
        include_str!("../../../skills/inference-snap-deployer/SKILL.md"),
    ),
    (
        "inference-snap-builder",
        include_str!("../../../skills/inference-snap-builder/SKILL.md"),
    ),
    (
        "anbox-cloud-deployer",
        include_str!("../../../skills/anbox-cloud-deployer/SKILL.md"),
    ),
    (
        "snapshot-manager",
        include_str!("../../../skills/snapshot-manager/SKILL.md"),
    ),
    (
        "budget-manager",
        include_str!("../../../skills/budget-manager/SKILL.md"),
    ),
    (
        "cloud-finops",
        include_str!("../../../skills/cloud-finops/SKILL.md"),
    ),
    (
        "resource-recovery",
        include_str!("../../../skills/resource-recovery/SKILL.md"),
    ),
    (
        "troubleshooting",
        include_str!("../../../skills/troubleshooting/SKILL.md"),
    ),
];

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SkillInfo {
    pub name: String,
    pub version: String,
    pub description: String,
}

fn frontmatter(text: &str, key: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return String::new();
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(rest) = line.strip_prefix(&format!("{key}:")) {
            return rest.trim().trim_matches('"').to_owned();
        }
    }
    String::new()
}

pub fn list() -> Vec<SkillInfo> {
    SKILLS
        .iter()
        .map(|(name, text)| SkillInfo {
            name: (*name).to_owned(),
            version: frontmatter(text, "version"),
            description: frontmatter(text, "description"),
        })
        .collect()
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct InstallOutcome {
    pub skill: String,
    pub path: String,
    pub installed: bool,
    pub note: String,
}

/// Where an agent keeps its skills. Only the Claude Code convention
/// (`~/.claude/skills/<name>/SKILL.md`) was verified for this build; other
/// agents need an explicit `--dir`.
pub fn agent_dir(agent: &str, explicit: Option<&Path>, home: Option<&Path>) -> AppResult<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    match agent {
        "claude" => home
            .map(|h| h.join(".claude").join("skills"))
            .ok_or_else(|| AppError::usage("HOME is not set; pass --dir")),
        "codex" | "antigravity" => Err(AppError::usage(format!(
            "the skills directory convention of {agent} was not verified for this build; pass --dir <directory>"
        ))),
        other => Err(AppError::usage(format!(
            "unknown agent {other:?}; use claude, codex or antigravity, or pass --dir"
        ))),
    }
}

pub fn install(names: &[String], all: bool, target: &Path) -> AppResult<Vec<InstallOutcome>> {
    let wanted: Vec<&(&str, &str)> = if all {
        SKILLS.iter().collect()
    } else {
        let mut found = Vec::new();
        for n in names {
            found.push(SKILLS.iter().find(|(s, _)| s == n).ok_or_else(|| {
                AppError::usage(format!("unknown skill {n:?}; see `skills list`"))
            })?);
        }
        found
    };
    if wanted.is_empty() {
        return Err(AppError::usage("name at least one skill, or pass --all"));
    }
    let mut outcomes = Vec::new();
    for (name, text) in wanted {
        let dir = target.join(name);
        let file = dir.join("SKILL.md");
        if dir.exists() {
            outcomes.push(InstallOutcome {
                skill: (*name).to_owned(),
                path: dir.display().to_string(),
                installed: false,
                note: "already exists; not overwritten".to_owned(),
            });
            continue;
        }
        std::fs::create_dir_all(&dir)
            .map_err(|e| AppError::failure(format!("{}: {e}", dir.display())))?;
        // `create_new` refuses to replace a file even if one appeared.
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .map_err(|e| AppError::failure(format!("{}: {e}", file.display())))?;
        f.write_all(text.as_bytes())
            .map_err(|e| AppError::failure(format!("{}: {e}", file.display())))?;
        outcomes.push(InstallOutcome {
            skill: (*name).to_owned(),
            path: file.display().to_string(),
            installed: true,
            note: "installed".to_owned(),
        });
    }
    Ok(outcomes)
}
