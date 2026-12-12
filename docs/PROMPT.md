# scaleway-client — Claude Code implementation prompt

Version 1.1 — 12 December 2026

Give this file to Claude Code together with `scaleway-client-spec.md`.

---

## 1. Your task

Build `scaleway-client`, a local-first Rust application, from an empty repository. It extends the official Scaleway MCP server with reusable environments, safe lifecycle workflows, FinOps, a local MCP server, agent skills and an inference chat.

Deliver working, tested code. A design, a scaffold or a set of TODOs is not the goal.

## 2. The two documents

- **`scaleway-client-spec.md` defines what to build.** It is the single source of truth. Copy it into the repository as `docs/SPEC.md` before anything else.
- **This prompt defines how to work.** If it ever disagrees with the spec on product behaviour, the spec wins.

The spec uses stable requirement IDs such as `DISC-02` or `LIFE-05`. Cite them in commit messages, test names or comments, and in `docs/acceptance.md`. That is how completion gets checked.

If the spec is missing, stop and ask for it. Do not rebuild the requirements from this prompt.

## 3. Why the safety rules are strict

This tool creates GPU instances that cost real money by the hour. It also handles a golden snapshot that cannot be rebuilt cheaply. A bug here means a forgotten H100 running for days, or a deleted snapshot. So the spec's invariants `INV-1` to `INV-9` outrank convenience, speed and elegance.

The ones most often broken by accident:

- **No guessed upstream schemas (INV-4).** Upstream tool names and arguments come from discovery or from recorded fixtures. A plausible-looking name copied from CLI docs is a guess.
- **No faked success (INV-9).** When something cannot be verified or is unsupported, the code says so and fails cleanly.
- **Cleanup cannot be skipped (INV-1, INV-2).** After the first remote mutation, every exit path goes through central compensation. Watch for early `?` returns.
- **No secrets anywhere (INV-5).** Not in logs, the journal, error messages, test fixtures or tool output.

## 4. What you may and may not do

The spec's section 11 is binding. In short:

| Action | Rule |
|---|---|
| Build, test, run with fakes | Go ahead |
| `scw version`, `scw mcp server list-tools`, `scw mcp server list-resources` with no credentials | Go ahead if `scw` is installed |
| Read-only Scaleway calls (discovery, inventory, billing reads) through a `read-only=true` upstream session, using a profile the owner already configured | Go ahead. Log what you called in `docs/progress.md` |
| Creating, changing or deleting cloud resources; SSH to guests; paid inference | Do not do this. It needs a separate, explicit authorization from the owner |
| `git push`, publishing, adding remotes | Do not do this without authorization |
| Writing to `~/.config/scw` or running `scw init` / `scw config set` | Never |

Credentials reach the `scw` child only through the owner's configured profile. Never print, copy or store a secret value, and never ask the owner to paste one. If no profile is configured, skip live read-only calls and note it. If you cannot prove a call is read-only, treat it as a mutation. Do not bypass tool permission prompts.

## 5. Working style

- Work autonomously. Make routine engineering decisions yourself and log them in `docs/progress.md` with a one-line reason.
- Ask a question only when a choice is hard to undo and the spec does not settle it.
- Work in small verified increments. Write tests before or alongside the code.
- Run the relevant tests after each phase. Commit locally after each green phase, if a Git identity exists.
- Never weaken or delete a test to make it pass. Fix the code, or record the defect.
- Report actual results. "Should work" is not a result.
- Inspect the repository first. Do not overwrite unrelated files.

## 6. Phase 0 — orientation

Do this before writing product code.

1. Inspect the repository and any existing instructions.
2. Copy the spec to `docs/SPEC.md`.
3. Create `AGENTS.md` with the permanent architecture and safety rules: the layer rule, INV-1 to INV-9, and the authorization table. Create `CLAUDE.md` that imports it and adds Claude Code specifics.
4. Create `docs/progress.md` (phase log, decisions, blockers) and `docs/acceptance.md` (one row per requirement ID and per gate AC-1 to AC-8: status, evidence, test name).
5. Research and record in `docs/upstream-contracts.md`, with the verification date:
   - the installed `scw` version, if any;
   - the output of `scw mcp server list-tools` and `list-resources`, run without credentials;
   - the tools and input schemas for each logical operation in DISC-03;
   - the MCP protocol revision in play. The spec flags that newer revisions may have no `initialize` handshake (DISC-02). Check the MCP specification and the chosen SDK;
   - the current version and client/server features of the MCP SDK you select;
   - how the `scw` child receives credentials and how to isolate it from global config (SEC-02, OD-2).
6. If a profile is configured, you may also run read-only upstream calls to record sanitized sample responses. Redact IDs you do not need, and every secret.
7. Choose the ownership marker format (CAT-05) and the exit code numbers (CLI-04). The spec leaves both to you. Record them in `docs/lifecycle.md` and the README.
8. If `scw` is absent or a tool cannot be found, mark that operation `UNVERIFIED` or `MISSING` in the contracts file. Build the adapter behind capability gating with clearly labelled synthetic fixtures. Never present a synthetic fixture as a recorded upstream response.

## 7. Build phases

Follow this order. Each phase ends when its tests pass and the four release gates are green for the code written so far.

| # | Phase | Spec sections | Done when |
|---|---|---|---|
| 1 | Workspace, domain types, ports, fakes, dependency-rule test | 2 | Domain compiles with no adapter dependency; transition and ownership tests pass |
| 2 | Upstream discovery, capability registry, credential adapter, child isolation | 3 | Fake upstream server drives negotiation, pagination, drift and isolation tests; `discover` works against the fake |
| 3 | SQLite catalog, journal, locks, leases, operations | 4 | Migration, intent-before-mutation, lease expiry and concurrent-process tests pass |
| 4 | Provisioning, fallback, central cleanup, reconciliation, signals | 5 | The full lifecycle matrix in spec 10.1 passes, including state-write failure and lost response |
| 5 | Build factory, capture, restore, artifact versioning | 6 (BUILD-01/02, ART) | Factory tests pass; the cleanup port provably cannot delete snapshots |
| 6 | Installer recipes: inference snap, Anbox Cloud | 6 (BUILD-03/04) | Recipes run against mock guests; unverified steps are gated and reported |
| 7 | Inference chat | 8 | SSE parser and command tests pass; mock end-to-end chat works |
| 8 | FinOps and monitoring | 7 | Actual/estimated/stale separation and plan/apply tests pass |
| 9 | CLI surface, local MCP server, skills, install scripts, CI, docs | 9, 10.4 | CLI/MCP parity tests pass; `--help` and `--version` work; skills install only on request |
| 10 | Acceptance | 10 | Every row in `docs/acceptance.md` is filled with evidence; release build succeeds |

Phase 4 is the heart of the product. Give it the most care. Build the fallback and cleanup logic against the `CloudProvisioner` port with a scriptable fake that can fail at every step, then test every failure boundary.

Recipes in phase 6 cannot be validated without a live guest. Implement what official documentation confirms, gate the rest, and say so. An honest gated recipe beats an invented configuration key.

## 8. Engineering baseline

- Stable Rust, Cargo workspace, committed `Cargo.lock`. Crate layout per spec 2.6; merge small crates if the boundaries stay enforced.
- Candidates: tokio, serde, clap, tracing, rmcp, a SQLite crate, reqwest with rustls, secrecy, indicatif, an SSH crate. Verify current versions on docs.rs before pinning. Do not invent APIs; read the docs for the version you pin.
- No `panic!`, `unwrap` or `expect` on fallible operational paths.
- No blocking I/O on async executor threads.
- Bounded buffers, deadlines and cancellation-aware polling everywhere.
- Subprocesses use argument vectors, never a shell string.

Release gates, run until clean:

```
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo build --locked --release
```

## 9. If you get blocked

- Preserve working progress and commit it locally.
- Record the blocker in `docs/progress.md`: what failed, what you tried, what is needed.
- Continue with phases that do not depend on the blocker.
- Do not provision paid infrastructure to get unblocked.

## 10. Final report

End with a report that states:

- repository location and architecture summary;
- the capability matrix: each upstream operation as verified, unverified or missing;
- implemented workflows, by requirement ID;
- test counts and the actual output status of the four release gates;
- release binary path, install and configuration commands;
- remaining blockers and open decisions (spec section 12);
- safety limitations, including that no cleanup guarantee holds across SIGKILL, outages or a lost machine;
- whether any real Scaleway call was made, and which.

Make no claim of live compatibility unless a live run was authorized and performed.

**Start with Phase 0 now.**
