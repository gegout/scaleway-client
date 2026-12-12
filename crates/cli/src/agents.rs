//! Agent integration (design-v2 section 10): register the local MCP server
//! in an agent's configuration and copy the skills.
//!
//! Every path and format written by default comes from the agent's own
//! documentation; `docs/agents.md` lists the sources. Anything else needs an
//! explicit `--config-path` or `--skills-dir`. Existing files are edited in
//! place (one entry, the rest byte for byte), backed up first and replaced
//! atomically. No secret is read into the output: only our own entry is ever
//! printed (INV-5).

use crate::output;
use crate::skills::SKILLS;
use clap::{Args, Subcommand, ValueEnum};
use scwc_application::error::{AppError, AppResult};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Name of the MCP server entry in every agent configuration.
pub const SERVER_NAME: &str = "scaleway-client";
/// Written next to an installed `SKILL.md`. It proves that this tool created
/// the directory and records the content it wrote.
const MARKER: &str = ".scaleway-client-skill.json";
const OPENCODE_SCHEMA: &str = "https://opencode.ai/config.json";

// ---------------------------------------------------------------- arguments

#[derive(Subcommand, Clone)]
pub enum AgentCommand {
    /// Register the local MCP server with an agent and copy the skills.
    /// Idempotent. Keeps every unrelated setting and backs up changed files.
    Install(InstallArgs),
    /// Show what is registered where, and the state of each skill. Read only.
    Status(StatusArgs),
    /// Remove the MCP entry and the skill directories this tool created.
    Uninstall(UninstallArgs),
}

#[derive(ValueEnum, Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// The user's own configuration, for every project.
    User,
    /// The current directory.
    Project,
}

#[derive(Args, Clone)]
pub struct InstallArgs {
    /// claude, codex, opencode, antigravity or generic.
    #[arg(long)]
    agent: String,
    #[arg(long, value_enum, default_value = "user")]
    scope: Scope,
    /// all, none, or a comma-separated list of skill names.
    #[arg(long, default_value = "all")]
    skills: String,
    /// MCP configuration file to edit instead of the documented default.
    #[arg(long)]
    config_path: Option<PathBuf>,
    /// Skills directory to use instead of the documented default.
    #[arg(long)]
    skills_dir: Option<PathBuf>,
    /// Binary to register. Default: the running executable.
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Print the planned changes. Writes nothing.
    #[arg(long)]
    dry_run: bool,
    /// Replace an MCP entry or a skill that differs from what this tool
    /// writes. A backup is made first.
    #[arg(long)]
    force: bool,
}

#[derive(Args, Clone)]
pub struct StatusArgs {
    /// One agent. Default: every supported agent.
    #[arg(long)]
    agent: Option<String>,
    /// One scope. Default: both.
    #[arg(long, value_enum)]
    scope: Option<Scope>,
    #[arg(long, requires = "agent")]
    config_path: Option<PathBuf>,
    #[arg(long, requires = "agent")]
    skills_dir: Option<PathBuf>,
}

#[derive(Args, Clone)]
pub struct UninstallArgs {
    /// claude, codex, opencode, antigravity or generic.
    #[arg(long)]
    agent: String,
    #[arg(long, value_enum, default_value = "user")]
    scope: Scope,
    #[arg(long)]
    config_path: Option<PathBuf>,
    #[arg(long)]
    skills_dir: Option<PathBuf>,
    /// Print the planned changes. Writes nothing.
    #[arg(long)]
    dry_run: bool,
    /// Also remove an entry or a skill that was modified after installation.
    #[arg(long)]
    force: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AgentKind {
    Claude,
    Codex,
    Opencode,
    Antigravity,
    Generic,
}

const REAL_AGENTS: [AgentKind; 4] = [
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Opencode,
    AgentKind::Antigravity,
];

impl AgentKind {
    fn parse(raw: &str) -> AppResult<Self> {
        match raw {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::Opencode),
            "antigravity" => Ok(Self::Antigravity),
            "generic" => Ok(Self::Generic),
            other => Err(AppError::usage(format!(
                "unknown agent {other:?}; use claude, codex, opencode, antigravity or generic"
            ))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Antigravity => "antigravity",
            Self::Generic => "generic",
        }
    }
}

// -------------------------------------------------------------- environment

/// Everything taken from the process environment, so tests can redirect it.
struct Env {
    home: Option<PathBuf>,
    xdg_config: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    cwd: PathBuf,
    path: Option<OsString>,
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

impl Env {
    fn from_process() -> AppResult<Self> {
        Ok(Self {
            home: env_dir("HOME"),
            xdg_config: env_dir("XDG_CONFIG_HOME"),
            codex_home: env_dir("CODEX_HOME"),
            cwd: std::env::current_dir()
                .map_err(|e| AppError::failure(format!("current directory: {e}")))?,
            path: std::env::var_os("PATH"),
        })
    }

    fn home(&self) -> AppResult<&Path> {
        self.home.as_deref().ok_or_else(|| {
            AppError::usage(
                "HOME is not set, so the agent's configuration cannot be located; pass --config-path <file> and --skills-dir <directory>",
            )
        })
    }

    /// `$XDG_CONFIG_HOME`, or `~/.config`.
    fn config_home(&self) -> AppResult<PathBuf> {
        match &self.xdg_config {
            Some(dir) => Ok(dir.clone()),
            None => Ok(self.home()?.join(".config")),
        }
    }

    fn find_on_path(&self, program: &str) -> Option<PathBuf> {
        let path = self.path.as_ref()?;
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .find(|candidate| is_executable(candidate))
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ------------------------------------------------------------------ targets

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Format {
    /// `{"mcpServers": {"<name>": {"command": "...", "args": [...]}}}`.
    /// Claude Code `.mcp.json`, Antigravity `mcp_config.json`, generic.
    McpServersJson,
    /// OpenCode V2: `{"mcp": {"servers": {"<name>": {"type": "local",
    /// "command": ["...", ...]}}}}`. Comments and trailing commas allowed.
    OpencodeJson,
    /// Codex: `[mcp_servers.<name>]` with `command` and `args`.
    CodexToml,
}

impl Format {
    fn label(self) -> &'static str {
        match self {
            Self::McpServersJson => "JSON, mcpServers.<name> = {command, args}",
            Self::OpencodeJson => {
                "JSON/JSONC, mcp.servers.<name> = {type: \"local\", command: [...]}"
            }
            Self::CodexToml => "TOML, [mcp_servers.<name>] command, args",
        }
    }
}

enum Target {
    File {
        format: Format,
        path: PathBuf,
    },
    /// Claude Code user scope: the documented way is `claude mcp add
    /// --scope user`. `state_file` (`~/.claude.json`) is only ever read.
    ClaudeCli {
        exe: Option<PathBuf>,
        state_file: Option<PathBuf>,
    },
    /// `generic` without `--config-path`: print a snippet, write nothing.
    Snippet,
}

struct Resolved {
    target: Target,
    notes: Vec<String>,
}

fn file_format(agent: AgentKind) -> Format {
    match agent {
        AgentKind::Claude | AgentKind::Antigravity | AgentKind::Generic => Format::McpServersJson,
        AgentKind::Opencode => Format::OpencodeJson,
        AgentKind::Codex => Format::CodexToml,
    }
}

/// OpenCode reads `opencode.json` and `opencode.jsonc`. Edit the one that
/// exists; refuse to choose when both do.
fn opencode_file(dir: &Path) -> AppResult<PathBuf> {
    let json = dir.join("opencode.json");
    let jsonc = dir.join("opencode.jsonc");
    match (json.exists(), jsonc.exists()) {
        (true, true) => Err(AppError::usage(format!(
            "both {} and {} exist and the OpenCode documentation does not say which one wins; pass --config-path <file>",
            json.display(),
            jsonc.display()
        ))),
        (false, true) => Ok(jsonc),
        _ => Ok(json),
    }
}

/// Where the MCP entry goes. `for_install` allows the documented Claude Code
/// fallback from user scope to project scope when `claude` is not on PATH.
fn mcp_target(
    agent: AgentKind,
    scope: Scope,
    explicit: Option<&Path>,
    env: &Env,
    for_install: bool,
) -> AppResult<Resolved> {
    let mut notes = Vec::new();
    if let Some(path) = explicit {
        let path = std::path::absolute(path)
            .map_err(|e| AppError::usage(format!("{}: {e}", path.display())))?;
        return Ok(Resolved {
            target: Target::File {
                format: file_format(agent),
                path,
            },
            notes,
        });
    }
    let target = match (agent, scope) {
        (AgentKind::Generic, _) => Target::Snippet,
        (AgentKind::Claude, Scope::Project) => Target::File {
            format: Format::McpServersJson,
            path: env.cwd.join(".mcp.json"),
        },
        (AgentKind::Claude, Scope::User) => {
            let exe = env.find_on_path("claude");
            if exe.is_none() && for_install {
                notes.push(format!(
                    "`claude` is not on PATH. The only documented way to register a user-scope server is `claude mcp add --scope user`, so the entry goes to project scope instead: {}. To register for every project, run: claude mcp add --scope user {SERVER_NAME} -- <binary> mcp serve",
                    env.cwd.join(".mcp.json").display()
                ));
                Target::File {
                    format: Format::McpServersJson,
                    path: env.cwd.join(".mcp.json"),
                }
            } else {
                Target::ClaudeCli {
                    exe,
                    state_file: env.home.as_ref().map(|h| h.join(".claude.json")),
                }
            }
        }
        (AgentKind::Codex, Scope::User) => {
            let dir = match &env.codex_home {
                Some(dir) => dir.clone(),
                None => env.home()?.join(".codex"),
            };
            Target::File {
                format: Format::CodexToml,
                path: dir.join("config.toml"),
            }
        }
        (AgentKind::Codex, Scope::Project) => {
            notes.push(
                "Codex loads a project `.codex/config.toml` only for trusted projects.".to_owned(),
            );
            Target::File {
                format: Format::CodexToml,
                path: env.cwd.join(".codex").join("config.toml"),
            }
        }
        (AgentKind::Opencode, Scope::User) => Target::File {
            format: Format::OpencodeJson,
            path: opencode_file(&env.config_home()?.join("opencode"))?,
        },
        (AgentKind::Opencode, Scope::Project) => Target::File {
            format: Format::OpencodeJson,
            path: opencode_file(&env.cwd)?,
        },
        (AgentKind::Antigravity, Scope::User) => Target::File {
            format: Format::McpServersJson,
            path: env
                .home()?
                .join(".gemini")
                .join("config")
                .join("mcp_config.json"),
        },
        (AgentKind::Antigravity, Scope::Project) => Target::File {
            format: Format::McpServersJson,
            path: env.cwd.join(".agents").join("mcp_config.json"),
        },
    };
    if agent == AgentKind::Claude && scope == Scope::Project {
        notes.push(
            "Claude Code asks for approval before it uses a project-scoped server from `.mcp.json`."
                .to_owned(),
        );
    }
    Ok(Resolved { target, notes })
}

/// Where the skills go, or `None` for `generic` without `--skills-dir`.
fn skills_target(
    agent: AgentKind,
    scope: Scope,
    explicit: Option<&Path>,
    env: &Env,
) -> AppResult<Option<PathBuf>> {
    if let Some(dir) = explicit {
        return std::path::absolute(dir)
            .map(Some)
            .map_err(|e| AppError::usage(format!("{}: {e}", dir.display())));
    }
    let dir = match (agent, scope) {
        (AgentKind::Generic, _) => return Ok(None),
        (AgentKind::Claude, Scope::User) => env.home()?.join(".claude").join("skills"),
        (AgentKind::Claude, Scope::Project) => env.cwd.join(".claude").join("skills"),
        (AgentKind::Codex, Scope::User) => env.home()?.join(".agents").join("skills"),
        (AgentKind::Codex, Scope::Project) => env.cwd.join(".agents").join("skills"),
        (AgentKind::Opencode, Scope::User) => env.config_home()?.join("opencode").join("skills"),
        (AgentKind::Opencode, Scope::Project) => env.cwd.join(".opencode").join("skills"),
        (AgentKind::Antigravity, Scope::User) => {
            env.home()?.join(".gemini").join("config").join("skills")
        }
        (AgentKind::Antigravity, Scope::Project) => env.cwd.join(".agents").join("skills"),
    };
    Ok(Some(dir))
}

// ------------------------------------------------------- JSON text editing

/// A small JSON reader that keeps byte positions, so one member can be added
/// or removed while every other byte of the file stays as it was. In relaxed
/// mode it accepts `//` and `/* */` comments and trailing commas (JSONC).
mod jsonc {
    use serde_json::Value;

    pub struct Member {
        pub key: String,
        pub key_start: usize,
        pub value: Node,
    }

    pub enum Kind {
        Object(Vec<Member>),
        Array(Vec<Node>),
        Scalar(Value),
    }

    pub struct Node {
        pub start: usize,
        pub end: usize,
        pub kind: Kind,
    }

    impl Node {
        pub fn members(&self) -> Option<&[Member]> {
            match &self.kind {
                Kind::Object(members) => Some(members),
                _ => None,
            }
        }

        /// The last member with this key: JSON readers keep the last one.
        pub fn get(&self, key: &str) -> Option<(usize, &Member)> {
            self.members()?
                .iter()
                .enumerate()
                .rev()
                .find(|(_, m)| m.key == key)
        }

        pub fn to_value(&self) -> Value {
            match &self.kind {
                Kind::Object(members) => Value::Object(
                    members
                        .iter()
                        .map(|m| (m.key.clone(), m.value.to_value()))
                        .collect(),
                ),
                Kind::Array(items) => Value::Array(items.iter().map(Node::to_value).collect()),
                Kind::Scalar(v) => v.clone(),
            }
        }
    }

    struct Parser<'a> {
        text: &'a str,
        bytes: &'a [u8],
        at: usize,
        relaxed: bool,
    }

    const MAX_DEPTH: usize = 128;

    impl Parser<'_> {
        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.at).copied()
        }

        fn fail<T>(&self, what: &str) -> Result<T, String> {
            let line = self.text[..self.at.min(self.text.len())]
                .bytes()
                .filter(|b| *b == b'\n')
                .count()
                + 1;
            Err(format!("{what} at line {line}"))
        }

        fn skip(&mut self) -> Result<(), String> {
            loop {
                match self.peek() {
                    Some(b' ' | b'\t' | b'\n' | b'\r') => self.at += 1,
                    Some(b'/') if self.relaxed => match self.bytes.get(self.at + 1) {
                        Some(b'/') => {
                            while !matches!(self.peek(), None | Some(b'\n')) {
                                self.at += 1;
                            }
                        }
                        Some(b'*') => match self.text[self.at + 2..].find("*/") {
                            Some(offset) => self.at += 2 + offset + 2,
                            None => return self.fail("unterminated comment"),
                        },
                        _ => return self.fail("unexpected `/`"),
                    },
                    _ => return Ok(()),
                }
            }
        }

        fn string(&mut self) -> Result<String, String> {
            let start = self.at;
            self.at += 1;
            loop {
                match self.peek() {
                    None => return self.fail("unterminated string"),
                    Some(b'\\') => self.at += 2,
                    Some(b'"') => {
                        self.at += 1;
                        break;
                    }
                    Some(_) => self.at += 1,
                }
            }
            match self
                .text
                .get(start..self.at)
                .map(serde_json::from_str::<String>)
            {
                Some(Ok(s)) => Ok(s),
                _ => {
                    self.at = start;
                    self.fail("invalid string")
                }
            }
        }

        fn value(&mut self, depth: usize) -> Result<Node, String> {
            if depth > MAX_DEPTH {
                return self.fail("nesting too deep");
            }
            self.skip()?;
            let start = self.at;
            match self.peek() {
                Some(b'{') => {
                    self.at += 1;
                    let mut members = Vec::new();
                    loop {
                        self.skip()?;
                        match self.peek() {
                            Some(b'}') => {
                                self.at += 1;
                                break;
                            }
                            Some(b'"') => {}
                            _ => return self.fail("expected a member name or `}`"),
                        }
                        let key_start = self.at;
                        let key = self.string()?;
                        self.skip()?;
                        if self.peek() != Some(b':') {
                            return self.fail("expected `:`");
                        }
                        self.at += 1;
                        let value = self.value(depth + 1)?;
                        members.push(Member {
                            key,
                            key_start,
                            value,
                        });
                        self.skip()?;
                        match self.peek() {
                            Some(b',') => {
                                self.at += 1;
                                self.skip()?;
                                if self.peek() == Some(b'}') && !self.relaxed {
                                    return self.fail("trailing comma");
                                }
                            }
                            Some(b'}') => {}
                            _ => return self.fail("expected `,` or `}`"),
                        }
                    }
                    Ok(Node {
                        start,
                        end: self.at,
                        kind: Kind::Object(members),
                    })
                }
                Some(b'[') => {
                    self.at += 1;
                    let mut items = Vec::new();
                    loop {
                        self.skip()?;
                        if self.peek() == Some(b']') {
                            self.at += 1;
                            break;
                        }
                        items.push(self.value(depth + 1)?);
                        self.skip()?;
                        match self.peek() {
                            Some(b',') => {
                                self.at += 1;
                                self.skip()?;
                                if self.peek() == Some(b']') && !self.relaxed {
                                    return self.fail("trailing comma");
                                }
                            }
                            Some(b']') => {}
                            _ => return self.fail("expected `,` or `]`"),
                        }
                    }
                    Ok(Node {
                        start,
                        end: self.at,
                        kind: Kind::Array(items),
                    })
                }
                Some(b'"') => {
                    let s = self.string()?;
                    Ok(Node {
                        start,
                        end: self.at,
                        kind: Kind::Scalar(Value::String(s)),
                    })
                }
                Some(_) => {
                    while !matches!(
                        self.peek(),
                        None | Some(b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b'/')
                    ) {
                        self.at += 1;
                    }
                    match self
                        .text
                        .get(start..self.at)
                        .map(serde_json::from_str::<Value>)
                    {
                        Some(Ok(v)) if self.at > start => Ok(Node {
                            start,
                            end: self.at,
                            kind: Kind::Scalar(v),
                        }),
                        _ => {
                            self.at = start;
                            self.fail("invalid value")
                        }
                    }
                }
                None => self.fail("unexpected end of file"),
            }
        }
    }

    pub fn parse(text: &str, relaxed: bool) -> Result<Node, String> {
        let mut p = Parser {
            text,
            bytes: text.as_bytes(),
            at: 0,
            relaxed,
        };
        let node = p.value(0)?;
        p.skip()?;
        if p.at != text.len() {
            return p.fail("unexpected content after the document");
        }
        if !relaxed {
            // The strict formats must also satisfy a full JSON parser.
            serde_json::from_str::<Value>(text).map_err(|e| e.to_string())?;
        }
        Ok(node)
    }

    /// An ordered JSON value to write: member order is ours to choose.
    #[derive(Clone)]
    pub enum J {
        S(String),
        A(Vec<String>),
        O(Vec<(String, J)>),
    }

    pub fn quote(s: &str) -> String {
        Value::String(s.to_owned()).to_string()
    }

    impl J {
        pub fn to_value(&self) -> Value {
            match self {
                J::S(s) => Value::String(s.clone()),
                J::A(items) => Value::Array(items.iter().cloned().map(Value::String).collect()),
                J::O(members) => Value::Object(
                    members
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_value()))
                        .collect(),
                ),
            }
        }

        fn array(items: &[String]) -> String {
            let inner: Vec<String> = items.iter().map(|s| quote(s)).collect();
            format!("[{}]", inner.join(", "))
        }

        /// Multi-line text. `indent` is the indentation of the line the
        /// value starts on; `unit` is one more level.
        pub fn render(&self, indent: &str, unit: &str) -> String {
            match self {
                J::S(s) => quote(s),
                J::A(items) => Self::array(items),
                J::O(members) if members.is_empty() => "{}".to_owned(),
                J::O(members) => {
                    let inner = format!("{indent}{unit}");
                    let lines: Vec<String> = members
                        .iter()
                        .map(|(k, v)| format!("{inner}{}: {}", quote(k), v.render(&inner, unit)))
                        .collect();
                    format!("{{\n{}\n{indent}}}", lines.join(",\n"))
                }
            }
        }

        pub fn compact(&self) -> String {
            match self {
                J::S(s) => quote(s),
                J::A(items) => Self::array(items),
                J::O(members) => {
                    let inner: Vec<String> = members
                        .iter()
                        .map(|(k, v)| format!("{}: {}", quote(k), v.compact()))
                        .collect();
                    format!("{{{}}}", inner.join(", "))
                }
            }
        }
    }

    /// Leading whitespace of the line that holds byte `at`.
    fn line_indent(text: &str, at: usize) -> &str {
        let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
        let line = &text[line_start..];
        let len = line
            .find(|c: char| c != ' ' && c != '\t')
            .unwrap_or(line.len());
        &line[..len]
    }

    /// One indentation level as this document writes it.
    fn indent_unit(text: &str) -> String {
        for line in text.lines() {
            let len = line
                .find(|c: char| c != ' ' && c != '\t')
                .unwrap_or(line.len());
            if len == 0 || len == line.len() {
                continue;
            }
            if line.starts_with('\t') {
                return "\t".to_owned();
            }
            if len <= 8 {
                return " ".repeat(len);
            }
        }
        "  ".to_owned()
    }

    fn insert_member(text: &str, object: &Node, key: &str, value: &J) -> String {
        let unit = indent_unit(text);
        let members = object.members().unwrap_or(&[]);
        let (at, replace_to, inserted) = match (members.first(), members.last()) {
            (Some(first), Some(last)) => {
                let multiline = text[object.start..first.key_start].contains('\n');
                let inserted = if multiline {
                    let indent = line_indent(text, last.key_start);
                    format!(",\n{indent}{}: {}", quote(key), value.render(indent, &unit))
                } else {
                    format!(", {}: {}", quote(key), value.compact())
                };
                (last.value.end, last.value.end, inserted)
            }
            _ => {
                let base = line_indent(text, object.start).to_owned();
                let child = format!("{base}{unit}");
                let member = format!("\n{child}{}: {}", quote(key), value.render(&child, &unit));
                let interior = &text[object.start + 1..object.end - 1];
                if interior.trim().is_empty() {
                    (
                        object.start + 1,
                        object.end - 1,
                        format!("{member}\n{base}"),
                    )
                } else {
                    // Only comments inside: keep them after the new member.
                    (object.start + 1, object.start + 1, member)
                }
            }
        };
        format!("{}{inserted}{}", &text[..at], &text[replace_to..])
    }

    fn set_in_value(root: &mut Value, path: &[&str], key: &str, value: Value) {
        let mut current = root;
        for p in path {
            let Value::Object(map) = current else { return };
            current = map
                .entry((*p).to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
        }
        if let Value::Object(map) = current {
            map.insert(key.to_owned(), value);
        }
    }

    /// Set `path.key = value`, creating missing objects on the way. Every
    /// byte outside the touched member is kept.
    pub fn set(
        text: &str,
        path: &[&str],
        key: &str,
        value: &J,
        relaxed: bool,
    ) -> Result<String, String> {
        let root = parse(text, relaxed)?;
        if root.members().is_none() {
            return Err("the top level is not an object".to_owned());
        }
        let mut object = &root;
        let mut depth = 0;
        for name in path {
            match object.get(name) {
                Some((_, member)) => {
                    if member.value.members().is_none() {
                        return Err(format!("`{name}` is not an object"));
                    }
                    object = &member.value;
                    depth += 1;
                }
                None => break,
            }
        }
        let missing = &path[depth..];
        let edited = if missing.is_empty() {
            match object.get(key) {
                Some((_, member)) => {
                    let indent = line_indent(text, member.key_start);
                    format!(
                        "{}{}{}",
                        &text[..member.value.start],
                        value.render(indent, &indent_unit(text)),
                        &text[member.value.end..]
                    )
                }
                None => insert_member(text, object, key, value),
            }
        } else {
            let mut name = key.to_owned();
            let mut wrapped = value.clone();
            for outer in missing.iter().rev() {
                wrapped = J::O(vec![(name, wrapped)]);
                name = (*outer).to_owned();
            }
            insert_member(text, object, &name, &wrapped)
        };
        // Prove the edit before anything is written.
        let mut expected = root.to_value();
        set_in_value(&mut expected, path, key, value.to_value());
        let actual = parse(&edited, relaxed)
            .map_err(|e| format!("internal error: the edited document does not parse ({e})"))?;
        if actual.to_value() != expected {
            return Err("internal error: the edit would change unrelated content".to_owned());
        }
        Ok(edited)
    }

    fn remove_once(
        text: &str,
        path: &[&str],
        key: &str,
        relaxed: bool,
    ) -> Result<Option<String>, String> {
        let root = parse(text, relaxed)?;
        let mut object = &root;
        for name in path {
            match object.get(name) {
                Some((_, member)) => object = &member.value,
                None => return Ok(None),
            }
        }
        let Some((index, member)) = object.get(key) else {
            return Ok(None);
        };
        let members = object.members().unwrap_or(&[]);
        let (from, to) = if let Some(next) = members.get(index + 1) {
            (member.key_start, next.key_start)
        } else if index > 0 {
            (members[index - 1].value.end, member.value.end)
        } else {
            let after = &text[member.value.end..object.end - 1];
            let mut end = member.value.end;
            if after.trim_start().starts_with(',') {
                end += after.len() - after.trim_start().len() + 1;
            }
            let before_blank = text[object.start + 1..member.key_start].trim().is_empty();
            let after_blank = text[end..object.end - 1].trim().is_empty();
            if before_blank && after_blank {
                (object.start + 1, object.end - 1)
            } else {
                (member.key_start, end)
            }
        };
        Ok(Some(format!("{}{}", &text[..from], &text[to..])))
    }

    fn remove_in_value(root: &mut Value, path: &[&str], key: &str) {
        let mut current = root;
        for p in path {
            match current.get_mut(*p) {
                Some(next) => current = next,
                None => return,
            }
        }
        if let Value::Object(map) = current {
            map.remove(key);
        }
    }

    /// Remove `path.key` (every copy of a duplicated key). `Ok(None)` when
    /// it is not there. Every byte outside the member is kept.
    pub fn remove(
        text: &str,
        path: &[&str],
        key: &str,
        relaxed: bool,
    ) -> Result<Option<String>, String> {
        let mut expected = parse(text, relaxed)?.to_value();
        remove_in_value(&mut expected, path, key);
        let mut current: Option<String> = None;
        for _ in 0..64 {
            match remove_once(current.as_deref().unwrap_or(text), path, key, relaxed)? {
                Some(next) => current = Some(next),
                None => break,
            }
        }
        let Some(edited) = current else {
            return Ok(None);
        };
        // Prove the edit before anything is written.
        let actual = parse(&edited, relaxed)
            .map_err(|e| format!("internal error: the edited document does not parse ({e})"))?;
        if actual.to_value() != expected {
            return Err("internal error: the edit would change unrelated content".to_owned());
        }
        Ok(Some(edited))
    }
}

use jsonc::J;

// ------------------------------------------------------------ MCP entries

/// What is under our server name in a configuration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EntryState {
    Absent,
    /// Exactly what this tool writes for this binary.
    Same,
    /// The shape this tool writes, pointing at another binary.
    OtherBinary,
    /// Something else under our name: left alone unless `--force`.
    Differs,
}

fn strings(v: &Value) -> Option<Vec<&str>> {
    v.as_array()?.iter().map(Value::as_str).collect()
}

/// `{"command": "<bin>", "args": ["mcp", "serve"]}`. `"type": "stdio"` and
/// an empty `env` mean the same thing and are accepted.
fn classify_mcp_servers(entry: &Value, binary: &str) -> EntryState {
    let Some(map) = entry.as_object() else {
        return EntryState::Differs;
    };
    let neutral = map.iter().all(|(k, v)| match k.as_str() {
        "command" | "args" => true,
        "type" => v == "stdio",
        "env" => v.as_object().is_some_and(serde_json::Map::is_empty),
        _ => false,
    });
    let args_ok = map.get("args").and_then(strings).as_deref() == Some(&["mcp", "serve"]);
    match map.get("command").and_then(Value::as_str) {
        Some(command) if neutral && args_ok => {
            if command == binary {
                EntryState::Same
            } else {
                EntryState::OtherBinary
            }
        }
        _ => EntryState::Differs,
    }
}

/// `{"type": "local", "command": ["<bin>", "mcp", "serve"]}`.
fn classify_opencode(entry: &Value, binary: &str) -> EntryState {
    let Some(map) = entry.as_object() else {
        return EntryState::Differs;
    };
    let only_ours = map.keys().all(|k| k == "type" || k == "command");
    let local = map.get("type").is_some_and(|t| t == "local");
    match map.get("command").and_then(strings).as_deref() {
        Some([command, "mcp", "serve"]) if only_ours && local => {
            if *command == binary {
                EntryState::Same
            } else {
                EntryState::OtherBinary
            }
        }
        _ => EntryState::Differs,
    }
}

fn json_path(format: Format) -> &'static [&'static str] {
    match format {
        Format::OpencodeJson => &["mcp", "servers"],
        _ => &["mcpServers"],
    }
}

fn json_entry(format: Format, binary: &str) -> J {
    match format {
        Format::OpencodeJson => J::O(vec![
            ("type".to_owned(), J::S("local".to_owned())),
            (
                "command".to_owned(),
                J::A(vec![
                    binary.to_owned(),
                    "mcp".to_owned(),
                    "serve".to_owned(),
                ]),
            ),
        ]),
        _ => J::O(vec![
            ("command".to_owned(), J::S(binary.to_owned())),
            (
                "args".to_owned(),
                J::A(vec!["mcp".to_owned(), "serve".to_owned()]),
            ),
        ]),
    }
}

/// The whole document for a file that does not exist yet.
fn json_fresh(format: Format, binary: &str) -> String {
    let mut wrapped = J::O(vec![(SERVER_NAME.to_owned(), json_entry(format, binary))]);
    for name in json_path(format).iter().rev() {
        wrapped = J::O(vec![((*name).to_owned(), wrapped)]);
    }
    if format == Format::OpencodeJson
        && let J::O(members) = &mut wrapped
    {
        members.insert(0, ("$schema".to_owned(), J::S(OPENCODE_SCHEMA.to_owned())));
    }
    format!("{}\n", wrapped.render("", "  "))
}

/// OpenCode V1 put server names directly under `mcp`. Only the V2 layout
/// (`mcp.servers`) is documented today, so a V1 file is not edited.
fn refuse_opencode_v1(root: &jsonc::Node) -> Result<(), String> {
    let Some((_, mcp)) = root.get("mcp") else {
        return Ok(());
    };
    let v1 = mcp.value.members().is_some_and(|members| {
        members.iter().any(|m| {
            m.key != "servers"
                && m.value.members().is_some_and(|inner| {
                    inner.iter().any(|i| i.key == "type" || i.key == "command")
                })
        })
    });
    if v1 {
        return Err(
            "this file lists servers directly under `mcp`, the OpenCode V1 layout. Only the V2 layout (`mcp.servers.<name>`) is verified, and the two are not mixed. Migrate the file (https://opencode.ai/docs/migrate-from-v1/) or add the server by hand; `agent install --agent generic` prints the command to register"
                .to_owned(),
        );
    }
    Ok(())
}

fn toml_entry_state(item: &toml_edit::Item, binary: &str) -> EntryState {
    let Some(table) = item.as_table_like() else {
        return EntryState::Differs;
    };
    let only_ours = table.iter().all(|(k, _)| k == "command" || k == "args");
    let args: Option<Vec<&str>> = table
        .get("args")
        .and_then(toml_edit::Item::as_array)
        .and_then(|a| a.iter().map(toml_edit::Value::as_str).collect());
    match table.get("command").and_then(toml_edit::Item::as_str) {
        Some(command) if only_ours && args.as_deref() == Some(&["mcp", "serve"]) => {
            if command == binary {
                EntryState::Same
            } else {
                EntryState::OtherBinary
            }
        }
        _ => EntryState::Differs,
    }
}

fn toml_entry_text(binary: &str) -> String {
    let mut doc = toml_edit::DocumentMut::new();
    toml_set(&mut doc, binary, false);
    doc.to_string()
}

fn toml_new_entry(binary: &str) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    table.insert("command", toml_edit::value(binary));
    let mut args = toml_edit::Array::new();
    args.push("mcp");
    args.push("serve");
    table.insert("args", toml_edit::value(args));
    table
}

fn toml_set(doc: &mut toml_edit::DocumentMut, binary: &str, separate: bool) -> bool {
    let servers = doc.entry("mcp_servers").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    });
    let Some(servers) = servers.as_table_like_mut() else {
        return false;
    };
    // Same shape, another binary: change the two values where they are.
    if let Some(existing) = servers.get_mut(SERVER_NAME)
        && toml_entry_state(existing, binary) == EntryState::OtherBinary
        && let Some(table) = existing.as_table_like_mut()
    {
        table.insert("command", toml_edit::value(binary));
        return true;
    }
    let mut table = toml_new_entry(binary);
    if separate {
        table.decor_mut().set_prefix("\n");
    }
    servers.remove(SERVER_NAME);
    servers.insert(SERVER_NAME, toml_edit::Item::Table(table));
    true
}

/// A parsed configuration file, or the reason it cannot be edited.
struct Config<'a> {
    format: Format,
    text: &'a str,
}

impl Config<'_> {
    fn relaxed(&self) -> bool {
        self.format == Format::OpencodeJson
    }

    fn blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// Parses the whole file. An error means: do not touch it.
    fn state(&self, binary: &str) -> Result<EntryState, String> {
        match self.format {
            Format::CodexToml => {
                let doc: toml_edit::DocumentMut = self
                    .text
                    .parse()
                    .map_err(|e| format!("invalid TOML: {e}"))?;
                let Some(servers) = doc.get("mcp_servers") else {
                    return Ok(EntryState::Absent);
                };
                let servers = servers
                    .as_table_like()
                    .ok_or_else(|| "`mcp_servers` is not a table".to_owned())?;
                Ok(servers
                    .get(SERVER_NAME)
                    .map_or(EntryState::Absent, |item| toml_entry_state(item, binary)))
            }
            Format::McpServersJson | Format::OpencodeJson => {
                // An empty file holds nothing to lose and nothing to parse.
                if self.blank() {
                    return Ok(EntryState::Absent);
                }
                let root = jsonc::parse(self.text, self.relaxed())
                    .map_err(|e| format!("invalid JSON: {e}"))?;
                if root.members().is_none() {
                    return Err("the top level is not a JSON object".to_owned());
                }
                if self.format == Format::OpencodeJson {
                    refuse_opencode_v1(&root)?;
                }
                let mut object = &root;
                for name in json_path(self.format) {
                    match object.get(name) {
                        Some((_, member)) if member.value.members().is_some() => {
                            object = &member.value;
                        }
                        Some(_) => return Err(format!("`{name}` is not an object")),
                        None => return Ok(EntryState::Absent),
                    }
                }
                Ok(object
                    .get(SERVER_NAME)
                    .map_or(EntryState::Absent, |(_, m)| {
                        let value = m.value.to_value();
                        if self.format == Format::OpencodeJson {
                            classify_opencode(&value, binary)
                        } else {
                            classify_mcp_servers(&value, binary)
                        }
                    }))
            }
        }
    }

    /// The file content with our entry set.
    fn with_entry(&self, binary: &str) -> Result<String, String> {
        match self.format {
            Format::CodexToml => {
                let mut doc: toml_edit::DocumentMut = self
                    .text
                    .parse()
                    .map_err(|e| format!("invalid TOML: {e}"))?;
                if !toml_set(&mut doc, binary, !self.blank()) {
                    return Err("`mcp_servers` is not a table".to_owned());
                }
                let edited = doc.to_string();
                let check = Config {
                    format: self.format,
                    text: &edited,
                };
                if check.state(binary)? != EntryState::Same {
                    return Err("internal error: the edited TOML does not read back".to_owned());
                }
                Ok(edited)
            }
            _ if self.blank() => Ok(json_fresh(self.format, binary)),
            _ => jsonc::set(
                self.text,
                json_path(self.format),
                SERVER_NAME,
                &json_entry(self.format, binary),
                self.relaxed(),
            ),
        }
    }

    /// The file content without our entry.
    fn without_entry(&self) -> Result<String, String> {
        match self.format {
            Format::CodexToml => {
                let mut doc: toml_edit::DocumentMut = self
                    .text
                    .parse()
                    .map_err(|e| format!("invalid TOML: {e}"))?;
                if let Some(servers) = doc
                    .get_mut("mcp_servers")
                    .and_then(toml_edit::Item::as_table_like_mut)
                {
                    servers.remove(SERVER_NAME);
                }
                Ok(doc.to_string())
            }
            _ => Ok(jsonc::remove(
                self.text,
                json_path(self.format),
                SERVER_NAME,
                self.relaxed(),
            )?
            .unwrap_or_else(|| self.text.to_owned())),
        }
    }
}

/// The entry exactly as it is written, for `--dry-run` and reports.
fn entry_text(format: Format, binary: &str) -> String {
    match format {
        Format::CodexToml => toml_entry_text(binary),
        _ => format!(
            "{}: {}",
            jsonc::quote(SERVER_NAME),
            json_entry(format, binary).render("", "  ")
        ),
    }
}

// --------------------------------------------------------------- file work

fn io_error(path: &Path, e: std::io::Error) -> AppError {
    AppError::failure(format!("{}: {e}", path.display()))
}

/// `None` when the file does not exist. Refuses what is not UTF-8 text.
fn read_optional(path: &Path) -> AppResult<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| {
            AppError::usage(format!(
                "{} is not UTF-8 text; it was left untouched",
                path.display()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path, e)),
    }
}

fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    // Civil date from a day count (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// Copy `path` to `<name>.bak-<UTC time>` next to it. Never overwrites.
fn backup(path: &Path) -> AppResult<PathBuf> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = utc_stamp();
    let content = std::fs::read(path).map_err(|e| io_error(path, e))?;
    for n in 0..100 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let candidate = path.with_file_name(format!("{name}.bak-{stamp}{suffix}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(&content)
                    .and_then(|()| file.sync_all())
                    .map_err(|e| io_error(&candidate, e))?;
                if let Ok(meta) = std::fs::metadata(path) {
                    std::fs::set_permissions(&candidate, meta.permissions())
                        .map_err(|e| io_error(&candidate, e))?;
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_error(&candidate, e)),
        }
    }
    Err(AppError::failure(format!(
        "{}: could not choose a backup name",
        path.display()
    )))
}

/// Temporary file in the same directory, then rename. The mode of an
/// existing file is kept. A symbolic link is followed, not replaced.
fn atomic_write(path: &Path, content: &str) -> AppResult<()> {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = real
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    std::fs::create_dir_all(&dir).map_err(|e| io_error(&dir, e))?;
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{name}.tmp-{}-{nanos}", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(content.as_bytes())?;
        if let Ok(meta) = std::fs::metadata(&real) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        std::fs::rename(&tmp, &real)
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_error(&real, e)
    })
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ------------------------------------------------------------------ reports

#[derive(Serialize, Default)]
pub struct McpReport {
    /// A file path, or the command that owns the registration.
    target: String,
    format: String,
    /// absent, registered, registered (other binary), differs, unknown.
    state: String,
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
    /// The exact entry or command line.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Serialize)]
pub struct SkillReport {
    skill: String,
    path: String,
    /// absent, up to date, outdated, differs, identical (unmanaged).
    state: String,
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
}

#[derive(Serialize)]
pub struct Report {
    agent: String,
    scope: Scope,
    dry_run: bool,
    changed: bool,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    binary: Option<String>,
    mcp: McpReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    skills_dir: Option<String>,
    skills: Vec<SkillReport>,
    notes: Vec<String>,
    /// `generic`: paste this into the agent's MCP configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    snippet: Option<Value>,
}

fn parse_refusal(path: &Path, reason: &str) -> AppError {
    AppError::usage(format!(
        "{}: {reason}. The file was left untouched. Fix it, or pass --config-path <file> to use another one",
        path.display()
    ))
}

// ------------------------------------------------------------------ install

fn resolve_binary(explicit: Option<&Path>) -> AppResult<String> {
    let path = match explicit {
        Some(path) => std::path::absolute(path)
            .map_err(|e| AppError::usage(format!("--binary {}: {e}", path.display())))?,
        None => std::env::current_exe()
            .map_err(|e| AppError::failure(format!("cannot find the running executable: {e}")))?,
    };
    if !path.is_absolute() || !path.is_file() {
        return Err(AppError::usage(format!(
            "{} is not an existing file; pass --binary <absolute path of scaleway-client>",
            path.display()
        )));
    }
    path.to_str().map(str::to_owned).ok_or_else(|| {
        AppError::usage(format!(
            "{} is not valid UTF-8 and cannot be written to a configuration file",
            path.display()
        ))
    })
}

fn selected_skills(raw: &str) -> AppResult<Vec<&'static (&'static str, &'static str)>> {
    match raw.trim() {
        "all" => Ok(SKILLS.iter().collect()),
        "none" | "" => Ok(Vec::new()),
        list => list
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|name| {
                SKILLS.iter().find(|(s, _)| *s == name).ok_or_else(|| {
                    AppError::usage(format!("unknown skill {name:?}; see `skills list`"))
                })
            })
            .collect(),
    }
}

fn claude_state(state_file: Option<&Path>, binary: &str) -> Option<EntryState> {
    let text = std::fs::read_to_string(state_file?).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    Some(
        root.get("mcpServers")
            .and_then(|servers| servers.get(SERVER_NAME))
            .map_or(EntryState::Absent, |entry| {
                classify_mcp_servers(entry, binary)
            }),
    )
}

fn run_claude(exe: &Path, args: &[&str]) -> AppResult<()> {
    let output = std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| AppError::failure(format!("{}: {e}", exe.display())))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr: String = String::from_utf8_lossy(&output.stderr)
        .chars()
        .take(400)
        .collect();
    Err(AppError::failure(format!(
        "`claude {}` failed ({}): {}",
        args.join(" "),
        output.status,
        stderr.trim()
    )))
}

fn state_label(state: Option<EntryState>) -> &'static str {
    match state {
        None => "unknown",
        Some(EntryState::Absent) => "absent",
        Some(EntryState::Same) => "registered",
        Some(EntryState::OtherBinary) => "registered (other binary)",
        Some(EntryState::Differs) => "differs",
    }
}

const DIFFERS_NOTE: &str = "an entry named `scaleway-client` exists but is not what this tool writes; it was not changed (use --force to replace it)";

fn install_mcp(
    resolved: &Target,
    binary: &str,
    dry_run: bool,
    force: bool,
    notes: &mut Vec<String>,
) -> AppResult<(McpReport, bool)> {
    match resolved {
        Target::Snippet => Ok((
            McpReport {
                target: "none".to_owned(),
                format: Format::McpServersJson.label().to_owned(),
                state: "unknown".to_owned(),
                action: "printed a snippet; nothing written (pass --config-path <file> to write a file in this format)".to_owned(),
                ..McpReport::default()
            },
            false,
        )),
        Target::ClaudeCli { exe, state_file } => {
            let Some(exe) = exe else {
                return Err(AppError::failure("`claude` is not on PATH"));
            };
            let add = [
                "mcp", "add", "--scope", "user", SERVER_NAME, "--", binary, "mcp", "serve",
            ];
            let remove = ["mcp", "remove", SERVER_NAME, "--scope", "user"];
            let state = claude_state(state_file.as_deref(), binary);
            let mut report = McpReport {
                target: format!("{} mcp add --scope user", exe.display()),
                format: "managed by Claude Code (stored in ~/.claude.json, which this tool only reads)".to_owned(),
                state: state_label(state).to_owned(),
                detail: Some(format!("{} {}", exe.display(), add.join(" "))),
                ..McpReport::default()
            };
            let replace = match state {
                Some(EntryState::Same) => {
                    report.action = "unchanged".to_owned();
                    report.detail = None;
                    return Ok((report, false));
                }
                Some(EntryState::Differs) if !force => {
                    report.action = "differs; not changed".to_owned();
                    report.detail = None;
                    notes.push(DIFFERS_NOTE.to_owned());
                    return Ok((report, false));
                }
                Some(EntryState::OtherBinary | EntryState::Differs) => true,
                Some(EntryState::Absent) | None => false,
            };
            if dry_run {
                report.action = if replace {
                    "would run `claude mcp remove` and then `claude mcp add`"
                } else {
                    "would run `claude mcp add`"
                }
                .to_owned();
                return Ok((report, true));
            }
            if replace {
                run_claude(exe, &remove)?;
            }
            run_claude(exe, &add)?;
            report.action = "registered with `claude mcp add --scope user`".to_owned();
            notes.push(
                "Claude Code keeps user-scope servers in its own file; no backup is made by this tool."
                    .to_owned(),
            );
            Ok((report, true))
        }
        Target::File { format, path } => {
            let existing = read_optional(path)?;
            let config = Config {
                format: *format,
                text: existing.as_deref().unwrap_or(""),
            };
            let state = config.state(binary).map_err(|e| parse_refusal(path, &e))?;
            let mut report = McpReport {
                target: path.display().to_string(),
                format: format.label().to_owned(),
                state: state_label(Some(state)).to_owned(),
                ..McpReport::default()
            };
            let verb = match state {
                EntryState::Same => {
                    report.action = "unchanged".to_owned();
                    return Ok((report, false));
                }
                EntryState::Differs if !force => {
                    report.action = "differs; not changed".to_owned();
                    notes.push(DIFFERS_NOTE.to_owned());
                    return Ok((report, false));
                }
                EntryState::Absent if existing.is_none() => "create the file with the entry",
                EntryState::Absent => "add the entry",
                EntryState::OtherBinary | EntryState::Differs => "replace the entry",
            };
            let edited = if state == EntryState::Differs {
                // Forced: drop the foreign entry, then write ours.
                let removed = config.without_entry().map_err(|e| parse_refusal(path, &e))?;
                Config {
                    format: *format,
                    text: &removed,
                }
                .with_entry(binary)
            } else {
                config.with_entry(binary)
            }
            .map_err(|e| parse_refusal(path, &e))?;
            report.detail = Some(entry_text(*format, binary));
            if dry_run {
                report.action = format!("would {verb}");
                if existing.is_some() {
                    report.backup = Some(format!(
                        "would be written as {}.bak-<UTC time>",
                        path.display()
                    ));
                }
                return Ok((report, true));
            }
            if existing.is_some() {
                report.backup = Some(backup(path)?.display().to_string());
            }
            atomic_write(path, &edited)?;
            report.action = match verb {
                "add the entry" => "added the entry",
                "replace the entry" => "replaced the entry",
                _ => "created the file with the entry",
            }
            .to_owned();
            Ok((report, true))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkillState {
    Absent,
    UpToDate,
    /// Same content, but no marker: someone else put it there.
    Unmanaged,
    /// Ours and unmodified, from an older version of this tool.
    Outdated,
    Differs,
}

impl SkillState {
    fn label(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::UpToDate => "up to date",
            Self::Unmanaged => "identical (not installed by `agent install`)",
            Self::Outdated => "outdated",
            Self::Differs => "differs",
        }
    }
}

/// The SHA-256 recorded when this tool wrote the skill, if it did.
fn marker_hash(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(MARKER)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if v.get("installed_by")? != SERVER_NAME {
        return None;
    }
    v.get("sha256")?.as_str().map(str::to_owned)
}

fn skill_state(dir: &Path, embedded: Option<&str>) -> SkillState {
    if !dir.exists() {
        return SkillState::Absent;
    }
    let Ok(current) = std::fs::read_to_string(dir.join("SKILL.md")) else {
        return SkillState::Differs;
    };
    let marker = marker_hash(dir);
    let unmodified = marker.as_deref() == Some(sha256_hex(&current).as_str());
    match (embedded == Some(current.as_str()), marker.is_some()) {
        (true, true) => SkillState::UpToDate,
        (true, false) => SkillState::Unmanaged,
        (false, _) if unmodified => SkillState::Outdated,
        (false, _) => SkillState::Differs,
    }
}

fn write_skill(dir: &Path, name: &str, text: &str) -> AppResult<()> {
    std::fs::create_dir_all(dir).map_err(|e| io_error(dir, e))?;
    atomic_write(&dir.join("SKILL.md"), text)?;
    let marker = serde_json::json!({
        "installed_by": SERVER_NAME,
        "skill": name,
        "tool_version": env!("CARGO_PKG_VERSION"),
        "sha256": sha256_hex(text),
    });
    atomic_write(&dir.join(MARKER), &format!("{marker:#}\n"))
}

fn install_skill(
    root: &Path,
    name: &str,
    text: &str,
    dry_run: bool,
    force: bool,
) -> AppResult<(SkillReport, bool)> {
    let dir = root.join(name);
    let state = skill_state(&dir, Some(text));
    let mut report = SkillReport {
        skill: name.to_owned(),
        path: dir.display().to_string(),
        state: state.label().to_owned(),
        action: String::new(),
        backup: None,
    };
    let (will, done) = match state {
        SkillState::UpToDate | SkillState::Unmanaged => {
            report.action = "unchanged".to_owned();
            return Ok((report, false));
        }
        SkillState::Differs if !force => {
            report.action = "differs; not overwritten (use --force)".to_owned();
            return Ok((report, false));
        }
        SkillState::Absent => ("would install", "installed"),
        SkillState::Outdated => ("would update", "updated"),
        SkillState::Differs => ("would overwrite", "overwritten"),
    };
    if dry_run {
        report.action = will.to_owned();
        return Ok((report, true));
    }
    let file = dir.join("SKILL.md");
    if state == SkillState::Differs && file.is_file() {
        report.backup = Some(backup(&file)?.display().to_string());
    }
    write_skill(&dir, name, text)?;
    report.action = done.to_owned();
    Ok((report, true))
}

fn install(args: &InstallArgs, env: &Env) -> AppResult<Report> {
    let agent = AgentKind::parse(&args.agent)?;
    let binary = resolve_binary(args.binary.as_deref())?;
    let wanted = selected_skills(&args.skills)?;
    let resolved = mcp_target(agent, args.scope, args.config_path.as_deref(), env, true)?;
    let mut notes = resolved.notes;
    let skills_dir = if wanted.is_empty() {
        None
    } else {
        skills_target(agent, args.scope, args.skills_dir.as_deref(), env)?
    };
    let (mcp, mut changed) = install_mcp(
        &resolved.target,
        &binary,
        args.dry_run,
        args.force,
        &mut notes,
    )?;
    let mut skills = Vec::new();
    match &skills_dir {
        Some(root) => {
            for (name, text) in wanted {
                let (report, did) = install_skill(root, name, text, args.dry_run, args.force)?;
                changed |= did;
                skills.push(report);
            }
        }
        None if wanted.is_empty() => notes.push("no skill was requested".to_owned()),
        None => notes.push(
            "skills were not copied: `generic` has no known skills directory; pass --skills-dir <directory>"
                .to_owned(),
        ),
    }
    if skills
        .iter()
        .any(|s| s.state == SkillState::Differs.label())
        && !args.force
    {
        notes.push(
            "a skill that differs from the shipped text was not overwritten (use --force; a backup is made)"
                .to_owned(),
        );
    }
    let snippet = (agent == AgentKind::Generic).then(|| {
        serde_json::json!({
            "mcpServers": { SERVER_NAME: { "command": binary, "args": ["mcp", "serve"] } }
        })
    });
    if agent == AgentKind::Generic {
        notes.push(format!(
            "register this command as a local stdio MCP server named `{SERVER_NAME}`: {binary} mcp serve"
        ));
    }
    let summary = match (args.dry_run, changed) {
        (_, false) => "nothing to change",
        (true, true) => "dry run: nothing was written; the planned changes are listed",
        (false, true) => "installed",
    };
    Ok(Report {
        agent: agent.name().to_owned(),
        scope: args.scope,
        dry_run: args.dry_run,
        changed: changed && !args.dry_run,
        summary: summary.to_owned(),
        binary: Some(binary),
        mcp,
        skills_dir: skills_dir.map(|d| d.display().to_string()),
        skills,
        notes,
        snippet,
    })
}

// ---------------------------------------------------------------- uninstall

/// Directories under `root` that carry our marker, plus the shipped names.
fn skill_dirs(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = SKILLS.iter().map(|(n, _)| (*n).to_owned()).collect();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().join(MARKER).is_file() && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

fn embedded(name: &str) -> Option<&'static str> {
    SKILLS.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

fn uninstall_skill(
    root: &Path,
    name: &str,
    dry_run: bool,
    force: bool,
) -> AppResult<Option<(SkillReport, bool)>> {
    let dir = root.join(name);
    let state = skill_state(&dir, embedded(name));
    if state == SkillState::Absent {
        return Ok(None);
    }
    let ours = marker_hash(&dir).is_some();
    let mut report = SkillReport {
        skill: name.to_owned(),
        path: dir.display().to_string(),
        state: state.label().to_owned(),
        action: String::new(),
        backup: None,
    };
    if !ours {
        report.action = "kept: not installed by `agent install`".to_owned();
        return Ok(Some((report, false)));
    }
    if state == SkillState::Differs && !force {
        report.action = "kept: modified after installation (use --force)".to_owned();
        return Ok(Some((report, false)));
    }
    if dry_run {
        report.action = "would remove".to_owned();
        return Ok(Some((report, true)));
    }
    for file in ["SKILL.md", MARKER] {
        let path = dir.join(file);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(&path, e)),
        }
    }
    // Only an empty directory goes: files added by the owner stay.
    report.action = if std::fs::remove_dir(&dir).is_ok() {
        "removed".to_owned()
    } else {
        "removed SKILL.md; the directory holds other files and was kept".to_owned()
    };
    Ok(Some((report, true)))
}

fn uninstall_mcp(
    target: &Target,
    dry_run: bool,
    force: bool,
    notes: &mut Vec<String>,
) -> AppResult<(McpReport, bool)> {
    // The binary path does not matter here: any entry of our shape is ours.
    let any = "";
    match target {
        Target::Snippet => Ok((
            McpReport {
                target: "none".to_owned(),
                format: Format::McpServersJson.label().to_owned(),
                state: "unknown".to_owned(),
                action: "nothing to remove: `generic` writes no file without --config-path"
                    .to_owned(),
                ..McpReport::default()
            },
            false,
        )),
        Target::ClaudeCli { exe, state_file } => {
            let state = claude_state(state_file.as_deref(), any);
            let mut report = McpReport {
                target: "claude mcp remove --scope user".to_owned(),
                format: "managed by Claude Code".to_owned(),
                state: state_label(state).to_owned(),
                ..McpReport::default()
            };
            match state {
                Some(EntryState::Absent) => {
                    report.action = "absent; nothing to remove".to_owned();
                    return Ok((report, false));
                }
                Some(EntryState::Differs) if !force => {
                    report.action = "differs; kept (use --force)".to_owned();
                    return Ok((report, false));
                }
                None => {
                    report.action =
                        "unknown: ~/.claude.json could not be read; nothing was removed. Run `claude mcp remove scaleway-client --scope user` if the server is registered".to_owned();
                    return Ok((report, false));
                }
                Some(_) => {}
            }
            let Some(exe) = exe else {
                report.action = "registered, but `claude` is not on PATH; run `claude mcp remove scaleway-client --scope user`".to_owned();
                return Ok((report, false));
            };
            let remove = ["mcp", "remove", SERVER_NAME, "--scope", "user"];
            report.detail = Some(format!("{} {}", exe.display(), remove.join(" ")));
            if dry_run {
                report.action = "would run `claude mcp remove`".to_owned();
                return Ok((report, true));
            }
            run_claude(exe, &remove)?;
            report.action = "removed with `claude mcp remove --scope user`".to_owned();
            Ok((report, true))
        }
        Target::File { format, path } => {
            let mut report = McpReport {
                target: path.display().to_string(),
                format: format.label().to_owned(),
                ..McpReport::default()
            };
            let Some(text) = read_optional(path)? else {
                report.state = "absent".to_owned();
                report.action = "no such file; nothing to remove".to_owned();
                return Ok((report, false));
            };
            let config = Config {
                format: *format,
                text: &text,
            };
            let state = config.state(any).map_err(|e| parse_refusal(path, &e))?;
            report.state = state_label(Some(state)).to_owned();
            match state {
                EntryState::Absent => {
                    report.action = "absent; nothing to remove".to_owned();
                    return Ok((report, false));
                }
                EntryState::Differs if !force => {
                    report.action = "differs; kept (use --force)".to_owned();
                    notes.push(
                        "the `scaleway-client` entry is not what this tool writes, so it was kept"
                            .to_owned(),
                    );
                    return Ok((report, false));
                }
                _ => {}
            }
            let edited = config
                .without_entry()
                .map_err(|e| parse_refusal(path, &e))?;
            if dry_run {
                report.action = "would remove the entry".to_owned();
                report.backup = Some(format!(
                    "would be written as {}.bak-<UTC time>",
                    path.display()
                ));
                return Ok((report, true));
            }
            report.backup = Some(backup(path)?.display().to_string());
            atomic_write(path, &edited)?;
            report.action = "removed the entry".to_owned();
            Ok((report, true))
        }
    }
}

fn uninstall(args: &UninstallArgs, env: &Env) -> AppResult<Report> {
    let agent = AgentKind::parse(&args.agent)?;
    let resolved = mcp_target(agent, args.scope, args.config_path.as_deref(), env, false)?;
    let mut notes = resolved.notes;
    let skills_dir = skills_target(agent, args.scope, args.skills_dir.as_deref(), env)?;
    let (mcp, mut changed) = uninstall_mcp(&resolved.target, args.dry_run, args.force, &mut notes)?;
    let mut skills = Vec::new();
    if let Some(root) = &skills_dir {
        for name in skill_dirs(root) {
            if let Some((report, did)) = uninstall_skill(root, &name, args.dry_run, args.force)? {
                changed |= did;
                skills.push(report);
            }
        }
    }
    if agent == AgentKind::Claude && args.scope == Scope::User {
        notes.push(
            "a project-scope entry written as a fallback lives in that project's `.mcp.json`; remove it there with `agent uninstall --agent claude --scope project`"
                .to_owned(),
        );
    }
    let summary = match (args.dry_run, changed) {
        (_, false) => "nothing to remove",
        (true, true) => "dry run: nothing was removed; the planned changes are listed",
        (false, true) => "uninstalled",
    };
    Ok(Report {
        agent: agent.name().to_owned(),
        scope: args.scope,
        dry_run: args.dry_run,
        changed: changed && !args.dry_run,
        summary: summary.to_owned(),
        binary: None,
        mcp,
        skills_dir: skills_dir.map(|d| d.display().to_string()),
        skills,
        notes,
        snippet: None,
    })
}

// ------------------------------------------------------------------- status

#[derive(Serialize)]
pub struct McpStatus {
    target: String,
    format: String,
    /// absent, registered, differs, unknown, or `unparsable: <reason>`.
    state: String,
    /// The registered command line, when the entry is ours.
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

#[derive(Serialize)]
pub struct SkillStatus {
    skill: String,
    state: String,
}

#[derive(Serialize)]
pub struct Status {
    agent: String,
    scope: Scope,
    mcp: McpStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    skills_dir: Option<String>,
    /// How many skills this binary ships.
    skills_shipped: usize,
    /// The skills found in `skills_dir`. Absent ones are not listed.
    skills: Vec<SkillStatus>,
    notes: Vec<String>,
}

/// The command of an entry of our shape, in either JSON layout.
fn registered_command(entry: &Value) -> Option<String> {
    match entry.get("command")? {
        Value::String(command) => Some(format!("{command} mcp serve")),
        list => strings(list).map(|parts| parts.join(" ")),
    }
}

fn file_status(format: Format, path: &Path) -> McpStatus {
    let mut status = McpStatus {
        target: path.display().to_string(),
        format: format.label().to_owned(),
        state: "absent".to_owned(),
        command: None,
    };
    let text = match read_optional(path) {
        Ok(Some(text)) => text,
        Ok(None) => return status,
        Err(e) => {
            status.state = format!("unparsable: {}", e.message);
            return status;
        }
    };
    let config = Config {
        format,
        text: &text,
    };
    match config.state("") {
        Err(e) => status.state = format!("unparsable: {e}"),
        Ok(EntryState::Absent) => {}
        Ok(EntryState::Differs) => status.state = "differs".to_owned(),
        Ok(EntryState::Same | EntryState::OtherBinary) => {
            status.state = "registered".to_owned();
            status.command = match format {
                Format::CodexToml => text.parse::<toml_edit::DocumentMut>().ok().and_then(|doc| {
                    doc.get("mcp_servers")?
                        .get(SERVER_NAME)?
                        .get("command")?
                        .as_str()
                        .map(|c| format!("{c} mcp serve"))
                }),
                _ => jsonc::parse(&text, config.relaxed()).ok().and_then(|root| {
                    let mut value = root.to_value();
                    for name in json_path(format) {
                        value = value.get(name)?.clone();
                    }
                    registered_command(value.get(SERVER_NAME)?)
                }),
            };
        }
    }
    status
}

fn status_one(
    agent: AgentKind,
    scope: Scope,
    config_path: Option<&Path>,
    skills_dir: Option<&Path>,
    env: &Env,
) -> Status {
    let mut notes = Vec::new();
    let mcp = match mcp_target(agent, scope, config_path, env, false) {
        Err(e) => McpStatus {
            target: "none".to_owned(),
            format: file_format(agent).label().to_owned(),
            state: "unknown".to_owned(),
            command: {
                notes.push(e.message);
                None
            },
        },
        Ok(resolved) => {
            notes.extend(resolved.notes);
            match resolved.target {
                Target::File { format, path } => file_status(format, &path),
                Target::Snippet => McpStatus {
                    target: "none".to_owned(),
                    format: Format::McpServersJson.label().to_owned(),
                    state: "unknown".to_owned(),
                    command: {
                        notes.push(
                            "`generic` has no known configuration file; pass --config-path <file>"
                                .to_owned(),
                        );
                        None
                    },
                },
                Target::ClaudeCli { exe, state_file } => {
                    if exe.is_none() {
                        notes.push("`claude` is not on PATH".to_owned());
                    }
                    let entry = state_file
                        .as_deref()
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .map(|root| {
                            root.get("mcpServers")
                                .and_then(|s| s.get(SERVER_NAME))
                                .cloned()
                        });
                    let (state, command) = match &entry {
                        None => ("unknown: ~/.claude.json is missing or unreadable", None),
                        Some(None) => ("absent", None),
                        Some(Some(e)) => match classify_mcp_servers(e, "") {
                            EntryState::Differs => ("differs", None),
                            _ => ("registered", registered_command(e)),
                        },
                    };
                    McpStatus {
                        target: state_file.map_or_else(
                            || "~/.claude.json".to_owned(),
                            |p| format!("{} (read only)", p.display()),
                        ),
                        format: "managed by `claude mcp add --scope user`".to_owned(),
                        state: state.to_owned(),
                        command,
                    }
                }
            }
        }
    };
    let dir = match skills_target(agent, scope, skills_dir, env) {
        Ok(dir) => dir,
        Err(e) => {
            notes.push(e.message);
            None
        }
    };
    let skills = dir.as_deref().map_or_else(Vec::new, |root| {
        skill_dirs(root)
            .into_iter()
            .filter_map(|name| {
                let text = embedded(&name);
                let state = skill_state(&root.join(&name), text);
                (state != SkillState::Absent).then(|| SkillStatus {
                    state: if text.is_none() {
                        "no longer shipped".to_owned()
                    } else {
                        state.label().to_owned()
                    },
                    skill: name,
                })
            })
            .collect()
    });
    Status {
        agent: agent.name().to_owned(),
        scope,
        mcp,
        skills_dir: dir.map(|d| d.display().to_string()),
        skills_shipped: SKILLS.len(),
        skills,
        notes,
    }
}

fn status(args: &StatusArgs, env: &Env) -> AppResult<Vec<Status>> {
    let agents = match &args.agent {
        Some(raw) => vec![AgentKind::parse(raw)?],
        None => REAL_AGENTS.to_vec(),
    };
    let scopes = match args.scope {
        Some(scope) => vec![scope],
        // An explicit file is one place, not two.
        None if args.config_path.is_some() || args.skills_dir.is_some() => vec![Scope::User],
        None => vec![Scope::User, Scope::Project],
    };
    let mut all = Vec::new();
    for agent in agents {
        for scope in &scopes {
            all.push(status_one(
                agent,
                *scope,
                args.config_path.as_deref(),
                args.skills_dir.as_deref(),
                env,
            ));
        }
    }
    Ok(all)
}

// ---------------------------------------------------------------------- run

fn print_report(report: &Report, json: bool) {
    if json {
        output::print(report, true);
        return;
    }
    // Text: the snippet is printed once, as JSON that can be pasted.
    let mut view = serde_json::to_value(report).unwrap_or(Value::Null);
    if let Some(map) = view.as_object_mut() {
        map.remove("snippet");
    }
    output::print(&view, false);
    if report.snippet.is_some()
        && let Some(binary) = &report.binary
    {
        println!("Paste this into the agent's MCP configuration:");
        print!("{}", json_fresh(Format::McpServersJson, binary));
    }
}

/// Entry point. Blocking: call it from a blocking thread.
pub fn run(command: &AgentCommand, json: bool) -> AppResult<()> {
    let env = Env::from_process()?;
    match command {
        AgentCommand::Install(args) => print_report(&install(args, &env)?, json),
        AgentCommand::Status(args) => output::print(&status(args, &env)?, json),
        AgentCommand::Uninstall(args) => print_report(&uninstall(args, &env)?, json),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> J {
        json_entry(Format::McpServersJson, "/bin/x")
    }

    #[test]
    fn jsonc_add_then_remove_restores_the_original_bytes() {
        let cases = [
            "{\n  \"a\": 1,\n  \"mcpServers\": {\n    \"other\": {\"command\": \"o\"}\n  }\n}\n",
            "{\n\t\"mcpServers\": {\n\t\t\"other\": {\n\t\t\t\"command\": \"o\"\n\t\t}\n\t},\n\t\"z\": [1, 2]\n}",
            "{\"mcpServers\": {\"other\": {\"command\": \"o\"}}}",
            "{\n    \"mcpServers\": {}\n}\n",
        ];
        for original in cases {
            let added = jsonc::set(original, &["mcpServers"], SERVER_NAME, &entry(), false)
                .unwrap_or_else(|e| panic!("{e}: {original}"));
            assert_ne!(added, original);
            let v: Value = serde_json::from_str(&added).unwrap();
            assert_eq!(v["mcpServers"][SERVER_NAME]["command"], "/bin/x");
            let removed = jsonc::remove(&added, &["mcpServers"], SERVER_NAME, false)
                .unwrap()
                .unwrap();
            assert_eq!(removed, original);
        }
    }

    #[test]
    fn jsonc_keeps_comments_and_trailing_commas() {
        let original = "{\n  // keep me\n  \"mcp\": {\n    \"servers\": {\n      \"a\": { \"type\": \"remote\", \"url\": \"https://x\", }, /* and me */\n    },\n  },\n}\n";
        let e = json_entry(Format::OpencodeJson, "/bin/x");
        let added = jsonc::set(original, &["mcp", "servers"], SERVER_NAME, &e, true).unwrap();
        assert!(added.contains("// keep me") && added.contains("/* and me */"));
        assert!(
            jsonc::parse(original, false).is_err(),
            "strict mode refuses"
        );
        let removed = jsonc::remove(&added, &["mcp", "servers"], SERVER_NAME, true)
            .unwrap()
            .unwrap();
        assert_eq!(removed, original);
    }

    #[test]
    fn jsonc_creates_missing_parents_and_replaces_in_place() {
        let added = jsonc::set("{}", &["mcp", "servers"], SERVER_NAME, &entry(), true).unwrap();
        let v = jsonc::parse(&added, true).unwrap().to_value();
        assert_eq!(v["mcp"]["servers"][SERVER_NAME]["args"][1], "serve");
        let other = json_entry(Format::McpServersJson, "/bin/y");
        let replaced = jsonc::set(&added, &["mcp", "servers"], SERVER_NAME, &other, true).unwrap();
        let v = jsonc::parse(&replaced, true).unwrap().to_value();
        assert_eq!(v["mcp"]["servers"][SERVER_NAME]["command"], "/bin/y");
        assert!(jsonc::set("[]", &["a"], "k", &entry(), false).is_err());
        assert!(jsonc::set("{\"a\": 3}", &["a"], "k", &entry(), false).is_err());
        assert!(jsonc::parse("{\"a\": 1,}", false).is_err());
        assert!(jsonc::parse("{\"a\": 1} x", true).is_err());
        assert!(jsonc::parse("{\"a\": tru}", true).is_err());
    }

    #[test]
    fn toml_add_then_remove_restores_the_original_bytes() {
        let original = "model = \"x\" # comment\n\n[mcp_servers.other]\ncommand = \"o\"\nargs = [\"a\"]\n\n[tui]\ntheme = \"dark\"\n";
        let config = Config {
            format: Format::CodexToml,
            text: original,
        };
        assert_eq!(config.state("/bin/x").unwrap(), EntryState::Absent);
        let added = config.with_entry("/bin/x").unwrap();
        assert!(added.contains(
            "[mcp_servers.scaleway-client]\ncommand = \"/bin/x\"\nargs = [\"mcp\", \"serve\"]\n"
        ));
        assert!(added.contains("model = \"x\" # comment"));
        let again = Config {
            format: Format::CodexToml,
            text: &added,
        };
        assert_eq!(again.state("/bin/x").unwrap(), EntryState::Same);
        assert_eq!(again.state("/bin/y").unwrap(), EntryState::OtherBinary);
        assert_eq!(again.without_entry().unwrap(), original);
    }

    #[test]
    fn entries_are_classified_by_shape() {
        let ours = serde_json::json!({"type": "stdio", "command": "/b", "args": ["mcp", "serve"], "env": {}});
        assert_eq!(classify_mcp_servers(&ours, "/b"), EntryState::Same);
        assert_eq!(classify_mcp_servers(&ours, "/c"), EntryState::OtherBinary);
        let edited =
            serde_json::json!({"command": "/b", "args": ["mcp", "serve"], "env": {"A": "b"}});
        assert_eq!(classify_mcp_servers(&edited, "/b"), EntryState::Differs);
        let oc = serde_json::json!({"type": "local", "command": ["/b", "mcp", "serve"]});
        assert_eq!(classify_opencode(&oc, "/b"), EntryState::Same);
        let off = serde_json::json!({"type": "local", "command": ["/b", "mcp", "serve"], "disabled": true});
        assert_eq!(classify_opencode(&off, "/b"), EntryState::Differs);
    }

    #[test]
    fn the_backup_stamp_is_a_utc_time() {
        let stamp = utc_stamp();
        assert_eq!(stamp.len(), 16);
        assert!(stamp.starts_with("20") && stamp.ends_with('Z') && stamp.contains('T'));
    }
}
