# CLAUDE.md

@AGENTS.md

## Claude Code specifics

- Rust lives in `~/.cargo/bin`; put it on `PATH` before running cargo.
- Run the four release gates before calling a phase done:
  `cargo fmt --all -- --check`,
  `cargo clippy --locked --all-targets --all-features -- -D warnings`,
  `cargo test --locked --all-features`, `cargo build --locked --release`.
- Lifecycle changes: run `cargo test -p scwc-application --test lifecycle`
  first. It is the spec 10.1 matrix and it is fast.
- Do not bypass a tool permission prompt, and do not get a denied action
  done another way. Record the blocker in `docs/progress.md` instead.
- The local MCP server can be registered with Claude Code:
  `claude mcp add scaleway-client -- scaleway-client mcp serve`.
- Skills are installed only when the owner asks:
  `scaleway-client skills install --all --agent claude`.
