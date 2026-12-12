# Agent integration

`scaleway-client agent install` registers the local MCP server
(`<binary> mcp serve`, server name `scaleway-client`) in an agent's
configuration and copies the skills. `agent status` reports what is
registered where. `agent uninstall` removes what `agent install` created and
nothing else. Design: `docs/design-v2.md`, section 10. Code:
`crates/cli/src/agents.rs`. Tests: `crates/cli/tests/agents.rs`.

Nothing is installed implicitly. `scripts/install.sh` calls
`agent install` only when it is given `--agent <name>`.

## Commands

```
scaleway-client agent install --agent <claude|codex|opencode|antigravity|generic>
        [--scope user|project] [--skills all|none|name,name]
        [--config-path FILE] [--skills-dir DIR] [--binary PATH]
        [--dry-run] [--force]
scaleway-client agent status [--agent X] [--scope user|project]
        [--config-path FILE] [--skills-dir DIR]
scaleway-client agent uninstall --agent X [--scope user|project]
        [--config-path FILE] [--skills-dir DIR] [--dry-run] [--force]
```

The commands need no `scaleway-client` configuration and make no network
call. Add `--json` (before `agent`) for one JSON document.

`--scope user` is the default. `--scope project` means the current
directory.

## What was verified

Verified on 12 December 2026. "Docs" means the agent's own published
documentation, read on that date. "Local" means the tool installed on the
build machine: its `--help` output, the documentation it ships, and the
shape (key names only, no values) of its existing files.

| Agent | MCP configuration: path and format | Skills location | Verified how |
|---|---|---|---|
| Claude Code, project | `<project>/.mcp.json`. JSON: `{"mcpServers": {"scaleway-client": {"command": "<binary>", "args": ["mcp", "serve"]}}}`. An entry without `type` is a stdio server. | `<project>/.claude/skills/<name>/SKILL.md` | Docs [1] [2]. Local: `claude` 2.1.346, `claude mcp add --help`. |
| Claude Code, user | No documented file to edit. The documented way is the command `claude mcp add --scope user scaleway-client -- <binary> mcp serve`. Claude Code stores the result in `~/.claude.json`. | `~/.claude/skills/<name>/SKILL.md` | Docs [1] [2]. Local: `claude mcp add --help` (option `-s, --scope`), and `~/.claude.json` has a top-level `mcpServers` map whose entries have `type`, `command`, `args`, `env`. |
| OpenAI Codex CLI, user | `~/.codex/config.toml`, or `$CODEX_HOME/config.toml`. TOML: `[mcp_servers.scaleway-client]` with `command = "<binary>"` and `args = ["mcp", "serve"]`. | `~/.agents/skills/<name>/SKILL.md` | Docs [3] [4] [5]. Local: `codex-cli` 0.155.1, `codex mcp add --help`, and `~/.codex/config.toml` holds a `[mcp_servers.<name>]` table with `command` and `args`. |
| OpenAI Codex CLI, project | `<project>/.codex/config.toml`, same format. Codex loads it for trusted projects only. | `<project>/.agents/skills/<name>/SKILL.md` | Docs [3] [4]. |
| OpenCode, user | `~/.config/opencode/opencode.json` or `opencode.jsonc`. JSON or JSONC (V2 layout): `{"mcp": {"servers": {"scaleway-client": {"type": "local", "command": ["<binary>", "mcp", "serve"]}}}}`. A new file also gets `"$schema": "https://opencode.ai/config.json"`. | `~/.config/opencode/skills/<name>/SKILL.md` | Docs [6] [7] [8]. OpenCode is not installed on the build machine. |
| OpenCode, project | `<project>/opencode.json` or `opencode.jsonc`, same format. | `<project>/.opencode/skills/<name>/SKILL.md` | Docs [6] [7] [8]. |
| Google Antigravity, user | `~/.gemini/config/mcp_config.json`. JSON: `{"mcpServers": {"scaleway-client": {"command": "<binary>", "args": ["mcp", "serve"]}}}`. | `~/.gemini/config/skills/<name>/SKILL.md` | Docs [9] [10]. Local: the documentation shipped with the Antigravity CLI (`agy`), `agy mcp add --help`, and an existing (empty) `~/.gemini/config/mcp_config.json`. |
| Google Antigravity, project | `<project>/.agents/mcp_config.json`, same format. | `<project>/.agents/skills/<name>/SKILL.md` | Docs [9] [10]. The documentation shipped with the CLI names the skills path but not this MCP path; the web documentation names both. |
| generic | None. The command prints the JSON snippet `{"mcpServers": {"scaleway-client": {"command": "<binary>", "args": ["mcp", "serve"]}}}`. With `--config-path FILE` it writes that format to the file. | None. Skills are copied only to `--skills-dir DIR`. | Not applicable. |

All four agents support skills as `<name>/SKILL.md` directories with YAML
front matter (`name`, `description`), so no agent needs a substitute such as
rules or `AGENTS.md` instructions.

Sources:

1. Claude Code, MCP: <https://code.claude.com/docs/en/mcp> (scopes; "Project
   scope"; `claude mcp add`, `claude mcp remove`).
2. Claude Code, skills: <https://code.claude.com/docs/en/skills> ("Where
   skills live").
3. Codex, MCP: <https://developers.openai.com/codex/mcp> (redirects to
   <https://learn.chatgpt.com/docs/extend/mcp?surface=cli>).
4. Codex, skills: <https://developers.openai.com/codex/skills> (redirects to
   <https://learn.chatgpt.com/docs/build-skills>).
5. Codex, environment variables:
   <https://developers.openai.com/codex/environment-variables> (`CODEX_HOME`).
6. OpenCode, MCP servers: <https://opencode.ai/docs/mcp-servers/>.
7. OpenCode, configuration: <https://opencode.ai/docs/config/>.
8. OpenCode, skills: <https://opencode.ai/docs/skills/>.
9. Antigravity, MCP: <https://antigravity.google/docs/mcp>.
10. Antigravity, skills: <https://antigravity.google/docs/skills>.

## What was not verified, and what the installer does about it

| Point | Behaviour |
|---|---|
| Claude Code user scope by editing a file | Not documented, so `~/.claude.json` is never written. It is read, to report the state and to skip a registration that is already there. The installer runs `claude mcp add --scope user`. When `claude` is not on `PATH`, the entry goes to project scope (`./.mcp.json`) and the output says so and prints the command to run later. Skills still go to `~/.claude/skills`. |
| `CLAUDE_CONFIG_DIR` | Not handled. Paths are `~/.claude.json` and `~/.claude/skills`. Use `--skills-dir` if Claude Code is configured to use another directory. |
| OpenCode with `XDG_CONFIG_HOME` set | The documentation names `~/.config/opencode` only. The installer uses `$XDG_CONFIG_HOME/opencode` when the variable is set, because `~/.config` is the XDG default. Use `--config-path` and `--skills-dir` if that is wrong for an installation. |
| OpenCode with both `opencode.json` and `opencode.jsonc` in one directory | The documentation does not say which one wins. Refused: pass `--config-path`. |
| OpenCode V1 layout (server names directly under `mcp`) | The current documentation describes V2 (`mcp.servers`) and says that V2 does not read names directly under `mcp`. A file in the V1 layout is refused and left untouched. A new file is written in the V2 layout; an OpenCode V1 installation will not read it. |
| OpenCode `.opencode/opencode.json` | Documented as a second project location. The installer writes `<project>/opencode.json` unless `--config-path` says otherwise. |
| Codex `~/.codex/skills` | Present on the build machine but not in the documentation. Not used. |
| Antigravity legacy skill paths (`~/.gemini/antigravity/skills`, `~/.gemini/skills`) | Documented as legacy or CLI-only. Not used. |
| Any other agent | Use `--agent generic` with `--config-path` and `--skills-dir`, or paste the snippet. |
| `HOME` not set | Refused: pass `--config-path` and `--skills-dir`. |

## Safety properties

- **One entry.** A configuration file is parsed, one entry is added or
  removed in the text, and every other byte stays as it was: other servers,
  other settings, comments, key order, indentation. The edit is checked
  before it is written: the result must parse and must equal the old
  document plus or minus that one entry.
- **Refusal.** A file that does not parse is refused with exit code 2 and is
  not touched. Claude Code and Antigravity files must be strict JSON.
  OpenCode files may contain comments and trailing commas. An empty file is
  treated as an empty configuration.
- **Backup.** Before an existing file is changed, a copy is written next to
  it as `<name>.bak-<UTC time>` (for example
  `config.toml.bak-20261212T101500Z`) with the same mode. A file that did
  not exist has no backup.
- **Atomic write.** Temporary file in the same directory, then rename. The
  mode of an existing file is kept. A symbolic link is followed, not
  replaced.
- **Idempotent.** A second run reports `changed: false` and
  `nothing to change`, and writes no backup.
- **`--dry-run`.** Prints the target file, the exact entry or the exact
  command line, the backup that would be made and the action per skill.
  Writes nothing.
- **Only our entry.** The entry is ours when it has the shape this tool
  writes (`command` and `args = ["mcp", "serve"]`; for OpenCode
  `type = "local"` and the three-element `command`). An entry under the same
  name with anything else in it (an `env`, a wrapper, `disabled`) is
  reported as `differs` and is neither replaced nor removed without
  `--force`.
- **Only our skills.** Each installed skill directory gets a marker file,
  `.scaleway-client-skill.json`, with the SHA-256 of the `SKILL.md` that was
  written. A directory without the marker is never overwritten or removed.
  A marked skill that was edited afterwards is reported as `differs` and
  kept; `--force` overwrites it (after a backup of `SKILL.md`) or removes
  it. A marked, unedited skill from an older version is updated.
  `agent uninstall` removes `SKILL.md` and the marker, and the directory
  only if it is then empty.
- **No secrets.** Reports show only the `scaleway-client` entry, never the
  rest of a configuration file. The registered command has no environment
  and no credentials: the server reads its own configuration, which holds
  secret references only.
- **The binary.** The registered path is absolute and must exist. The
  default is the running executable; `--binary` overrides it. Run
  `agent install` again after moving the binary.

## Skill states

| State | Meaning | `install` | `uninstall` |
|---|---|---|---|
| `absent` | no such directory | installs | nothing |
| `up to date` | ours, same text as this binary ships | nothing | removes |
| `outdated` | ours, unedited, older text | updates | removes |
| `differs` | edited after installation, or not ours and different | keeps; `--force` overwrites after a backup | keeps; `--force` removes if ours |
| `identical (not installed by agent install)` | same text, no marker (for example from `skills install`) | nothing | keeps |

`skills install` is unchanged: it copies to `~/.claude/skills` or `--dir`,
never overwrites, and writes no marker.

## After installing

- Claude Code asks for approval before it uses a project-scoped server from
  `.mcp.json`. `claude mcp get scaleway-client` shows the status.
- Codex reads a project `.codex/config.toml` only in a trusted project.
- Restart the agent, or reload its MCP servers, so that it starts
  `scaleway-client mcp serve`.
- The server needs `~/.config/scaleway-client/config.toml`. Check it with
  `scaleway-client config validate`.
