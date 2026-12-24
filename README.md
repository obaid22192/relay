# Relay (`rly`)

Relay runs a team of coding-agent CLIs (Claude Code, Antigravity) on one Git repository. Each agent works in its own isolated workspace, every change is checkpointed, and a Shadow Gate verifies changes together before `rly promote` turns them into a normal Git commit. The design is in `Relay-idea.md`; what is known not to work yet is in `KNOWN-LIMITS.md`.

Status: Slices 1–3 and the Wave 4 hardening pass are done. The TUI and web surfaces (Slice 4) are not built. Use it for trials, not for work you cannot afford to redo.

## Requirements

- **Rust** stable (built with 1.100).
- **Git 2.38 or newer.** Relay uses `git merge-tree --write-tree`. Check with `git --version`. Ubuntu 20.04 ships 2.25, which is too old.
- For real agents: `claude` (Claude Code) and/or `agy` (Antigravity 1.6.3) on `PATH`, signed in.
- Windows 10/11 is the tested platform. Linux passes the automated tests in WSL2 (303 tests, 2026-12-24; see "Test on Linux"), but no real agents have been run there. macOS has not been tried.

## Build

```
cargo build --workspace
```

This produces `target\debug\rly.exe` (the CLI) and `target\debug\rlyd.exe` (the daemon). Put both in the same folder on your `PATH`, or call `rly` by its full path. Copy them out of `target\debug` before long sessions, because a running daemon locks the files and blocks the next build.

## Test

### Automated tests (no model tokens, no real agents)

```
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Expected on Windows: no warnings, 310 tests passed, 0 failed. The suites start real `rlyd` processes on random local ports and stop them again; they use mock CLIs, never the real `claude` or `agy`.

### Live smoke test (Windows, no model tokens)

```
cargo build --workspace
powershell -ExecutionPolicy Bypass -File scripts\smoke.ps1
```

The script plays two workers itself against a real daemon in a temporary repo. It checks soft leases, hook warnings, the automatic gate failure, self-heal across a daemon restart, and promote. It prints one `CHECK` line per assertion and `Summary: 14 of 14 checks passed`; the exit code is 1 if any check fails.

### Live two-agent run (Windows, spends real model tokens)

```
powershell -ExecutionPolicy Bypass -File scripts\live-two-agent.ps1
powershell -ExecutionPolicy Bypass -File scripts\live-two-agent.ps1 -CheckoutCli agy
```

The first form uses two `claude` workers on Haiku; the second runs one worker on `agy` (`gemini-4-neon-low`). Each run takes a few minutes, prints `[PASS]`/`[FAIL]` per assertion, stops everything it started and leaves its temp repos for inspection. Last results: 21 of 21 with `-CheckoutCli agy` (2026-12-24).

### Test on Linux (WSL2)

One-time setup inside WSL, without `sudo`:

```
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -c clippy
git --version        # must be 2.38 or newer; if not, install a newer Git and put it first on PATH
```

Then, from a clone inside the Linux filesystem (building under `/mnt/c` is slow):

```
git clone /mnt/c/Users/<you>/Documents/Projects/relay ~/relay
cd ~/relay
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Expected: no warnings, 303 tests passed, 0 failed (a few tests are Windows-only).

## Use

All commands run from inside your Git repository (or pass `--repo <path>`). Add `--json` for machine-readable output and `--help` to any command for its options.

### 1. Set up a repository

```
rly init --verify-cmd "cargo check"
```

This writes `relay.toml` and creates `.relay\`. The verification command is what the Shadow Gate runs on every candidate change; its exit code is the verdict. Anything it leaves running in the background is stopped when it exits. Commit `relay.toml`.

### 2. Try the flow by hand (no agents)

```
rly ws create ws-a --agent worker-a --role worker     # isolated copy under .relay\workspaces\ws-a
#   ...edit files in .relay\workspaces\ws-a...
rly checkpoint ws-a -m "what changed" --ready         # snapshot and queue it for the gate
rly gate run                                          # verify queued changes in order
rly gate status                                       # queued / integrated / failed / conflict
rly log                                               # the state history
rly promote -m "commit message"                       # write the verified result as a Git commit
```

Other workspace commands: `rly ws list`, `rly rewind <ws> <state-id>`, `rly fork <ws> <new-ws>`.

**Promote commits only what the gate verified.** If the target branch received commits after the gate ran, `rly promote` refuses and changes nothing; run `rly gate run` (it re-verifies on top of the branch) and then the same `rly promote` again. `--branch <name>` promotes to another branch, `--ws <name>` promotes one workspace's work.

### 3. Run agents through the daemon

```
rly daemon serve --port 7501          # foreground; or let `rly up` / `rly run` start it
rly run --cli claude --model haiku --name worker-a --permission-mode accept-edits "your task"
rly run --cli agy --model gemini-4-neon-low --name worker-b "your task"
rly daemon status                     # agents, context use, cost, pending approvals
rly daemon stop
```

- A headless `claude` agent **cannot edit files** unless you pass `--permission-mode` (`accept-edits`, `auto` or `plan`). Relay never sets one by itself.
- `agy` agents edit without that option, and are **not confined to their workspace** (see `KNOWN-LIMITS.md` 6.1).
- With the daemon running, a `--ready` checkpoint triggers the gate automatically. A failed change is sent back to its agent with the diagnostic, up to `[gate] max_self_heal_attempts` times, then escalated to the lead. Watch it with `rly gate heal`.
- Agents get Relay's MCP tools (bus, checkpoint, team control) and edit hooks automatically for the session; nothing is written to your global Claude Code or Antigravity config.

Teams: `rly team` lists and creates blueprints in `.relay\teams\*.toml`; `rly up --team <name>` boots one. `rly handoff <agent>` and `rly compute <agent> ...` restart an agent with a fresh context or a different model, carrying a handoff brief.

### 4. Coordination between agents

```
rly leases                                  # which agent is editing which symbols
rly alerts                                  # soft-lease warnings that were delivered
rly bus send "#team-decisions" "message"    # shared channels; dm:<agent> for direct messages
rly bus read --channel "#gate-events"
```

When an agent is about to edit a file that depends on a symbol another agent is changing, Relay warns it. By default this is a warning that reaches the model with the edit; set `[semantic] block_on_collision = true` in `relay.toml` to block the edit instead.

### 5. Useful settings in `relay.toml`

| Setting | Default | Meaning |
|---|---|---|
| `[verification] command`, `timeout_secs` | — , 300 | The gate's verification command and its time limit |
| `[semantic] block_on_collision` | `false` | Block edits on a soft-lease collision instead of warning |
| `[gate] auto_run`, `self_heal`, `max_self_heal_attempts` | `true`, `true`, 3 | Automatic gate runs and the fix loop |
| `[telemetry] default_context_window` | 200000 | Context window for CLIs that do not report one |
| `[telemetry.context_windows]` | empty | Window per model id or prefix, e.g. `"gemini-4" = 1000000` |

Set the context window for `agy` models here: `agy` does not report one, and context-driven handoffs depend on it.

## Where things are

- `.relay\relay.db` — state history, leases, daemon state (not committed)
- `.relay\workspaces\<name>` — agent workspaces; `.relay\shadow` — the gate's merge workspace
- `refs/relay/*` — Relay's Git refs; your branches are only touched by `rly promote`
- `crates\` — `rly-core`, `rly-gate`, `rly-runtime`, `rly-daemon`, `rly-mcp`, `rly-cli`
