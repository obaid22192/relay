# Relay (`rly`)

Relay runs a team of coding-agent CLIs (Claude Code, Antigravity) on one Git repository. Each agent works in its own isolated workspace, every change is checkpointed, and a Shadow Gate verifies changes together before `rly promote` turns them into a normal Git commit. The design is in `Relay-idea.md`; what is known not to work yet is in `KNOWN-LIMITS.md`.

Status: Slices 1–4 are built: the core, the team runtime, the semantic layer, and the operator surfaces (`rly tui` and a read-only web page). Use it for trials, not for work you cannot afford to redo, and read `KNOWN-LIMITS.md` 6.1 and 6.11 before you run agents you do not trust: agents are not securely contained.

## Requirements

- **Rust** stable (built with 1.100).
- **Git 2.38 or newer.** Relay uses `git merge-tree --write-tree`. `rly init` and the daemon check this and stop with a message that names both versions. Ubuntu 20.04 ships 2.25, which is too old.
- For real agents: `claude` (Claude Code) and/or `agy` (Antigravity 1.6.3) on `PATH`, signed in.
- Windows 10/11 is the tested platform. Linux passes the automated tests and the shell smoke script in WSL2 (see "Test on Linux"), but no real agents have been run there. macOS passes the automated tests in CI (`.github/workflows/ci.yml`, which also runs Windows and Linux), but nobody has run Relay on a Mac by hand.

## Build

```
cargo build --workspace
```

This produces `target\debug\rly.exe` (the CLI) and `target\debug\rlyd.exe` (the daemon). Put both in the same folder on your `PATH`, or call `rly` by its full path. Copy them out of `target\debug` before long sessions, because a running daemon locks the files and blocks the next build.

## Test

### Automated tests (no model tokens, no real agents)

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Expected on Windows: no differences, no warnings, 550 tests passed, 0 failed. The suites start real `rlyd` processes on random local ports and stop them again; they use mock CLIs, never the real `claude` or `agy`.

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

Expected: no warnings, more than 530 tests passed, 0 failed (a few tests are Windows-only). The smoke test for Linux and macOS is `sh scripts/smoke.sh` (same 16 checks as the PowerShell one; it needs `curl`; it builds the binaries, or takes a folder that holds them as its argument).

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

**Promote does not take changes to Relay's own configuration silently.** If the verified result changes `relay.toml` or a team blueprint under `.relay/teams/`, `rly promote` refuses, lists the paths and prints a `git diff` command to review them; `rly promote --allow-config-change` then lands it.

**Promote commits only what the gate verified.** If the target branch received commits after the gate ran, `rly promote` refuses and changes nothing; run `rly gate run` (it re-verifies on top of the branch) and then the same `rly promote` again. A commit that lands on the branch during the promote itself is never dropped: the promote is refused the same way. When promoting onto the checked-out branch, files you edited meanwhile are not overwritten; if they are in the way, the branch still moves and promote tells you how to bring the checkout in line. `--branch <name>` promotes to another branch, `--ws <name>` promotes one workspace's work.

### 3. Run agents through the daemon

```
rly daemon serve --port 7501          # foreground; or let `rly up` / `rly run` start it
rly run --cli claude --model haiku --name worker-a --permission-mode accept-edits "your task"
rly run --cli agy --model gemini-4-neon-low --name worker-b "your task"
rly daemon status                     # agents, context use, cost, pending approvals
rly daemon stop
```

- A headless `claude` agent **cannot edit files** unless you give it a permission mode (`accept-edits`, `auto` or `plan`): `--permission-mode` on `rly run`, or `permission_mode = "accept-edits"` in that agent's table of a team blueprint. Relay passes none by itself. A Lead agent that spawns workers through Relay's MCP tool can give them `accept-edits` or `plan`, never `auto`, and can only start `claude` or `agy`.
- `agy` agents edit without that option. Relay **confines them to their workspace** by default (session settings plus `agy`'s terminal sandbox): they cannot write outside it, their commands run without network, and a command that would have to leave the sandbox is refused and ends the turn. The one exception is the exact `[verification] command`, which may run outside the sandbox when it contains no shell operators or wildcards. The folders `.agents`, `.agent`, `_agents`, `_agent`, `.gemini` and `.claude` and the file `.mcp.json` in an `agy` workspace are read-only for the agent (where the project has none, Relay creates an empty placeholder folder of that name, which checkpoints ignore), so `agy` workers cannot edit a project's own agent configuration. `RLY_AGY_CONFINE=off` in the daemon's environment turns all of this off.
- **This confinement stops accidents, not a hostile model.** Code an agent writes is run unconfined when the agent itself runs the verification command, and an unconfined agent running as your user can read the operator token (see "Tokens" below). Checked live on Windows 11 only. See `KNOWN-LIMITS.md` 6.1, 6.3, 6.4, 6.11 and 6.14.
- **The Shadow Gate runs the verification command in a sandbox on Windows** (low integrity): it cannot read Relay's token files and writes only the shadow workspace, a temp folder and caches of its own under `.relay\`. The first run is therefore a cold build, and dependencies must be there already (`cargo fetch`). A command that needs Git for Windows' `sh` or `bash`, or writes under your profile, fails with a hint; `sandbox = "off"` in the `[verification]` table of `relay.toml` turns the sandbox off. On Linux and macOS the command runs as you. `KNOWN-LIMITS.md` 6.21 has what it does and does not stop.
- With the daemon running, a `--ready` checkpoint triggers the gate automatically. A failed change is sent back to its agent with the diagnostic, up to `[gate] max_self_heal_attempts` times, then escalated to the lead. Watch it with `rly gate heal`.
- Agents get Relay's MCP tools (bus, checkpoint, team control) and edit hooks automatically for the session; nothing is written to your global Claude Code or Antigravity config.
- **Tokens.** Each agent that `rlyd` starts gets a token of its own, which its MCP tools, hooks and `rly` commands use: bus, checkpoints, rewind, leases and alerts for its own workspace and under its own name, a fork, an unforced handoff of itself (a Lead: of any running agent), and team control within limits (only `claude` or `agy`, no own binary, environment or extra arguments, never under the name of a running agent). The token in `.relay/daemon.json` only reads. Everything else needs the *operator token*, which `rlyd` keeps in a file outside the repository (`%LOCALAPPDATA%\relay\operator` on Windows, `~/.local/state/relay/operator` elsewhere, or `RLY_OPERATOR_DIR`) and which every `rly` command you run reads by itself: spawning, stopping and prompting agents, approvals, promote, the gate, the TUI and the web page. An agent that asks for more gets a refusal that says which token it needs. In a supervised team (`mode = "supervised"` in the blueprint's `[team]` table) an agent's spawn, escalation or handoff waits for your approval. In an autonomous team it does not, with one exception: a confined agent (`agy`) that asks for an unconfined one (`claude`), or hands one off with instructions of its own, waits for you. This protects against accidents and confined agents, not against a hostile unconfined one: `KNOWN-LIMITS.md` 6.11 and 6.15.
- Upgrading: stop a daemon from an older build before you install this one (`rly daemon stop` of the new build cannot stop it; end the process instead).

Teams: `rly team` lists and creates blueprints in `.relay\teams\*.toml`; `rly up --team <name>` boots one. Commit a new blueprint before you promote onto the checked-out branch: promote refuses a dirty working tree. `rly handoff <agent>` and `rly compute <agent> ...` restart an agent with a fresh context or a different model, carrying a handoff brief. `rly compute` takes `--permission-mode` like `rly run`; without it the agent keeps its blueprint's mode, else its present one, in the new CLI's words.

### 4. Watch and steer: `rly tui` and the web page

```
rly tui                 # live dashboard in the terminal; `?` lists the keys, `q` quits
rly tui --snapshot      # print one frame as text and exit (for scripts and bug reports)
rly ui                  # print the link to the read-only web page; --open opens it
```

Both need a running daemon and read everything from it.

- **`rly tui`** shows the agents with their context gauges, tokens and cost, the state history as a graph, the Shadow Gate queue, pending approvals and soft-lease alerts. Keys: `h` hand off the selected agent, `e` switch its CLI, model or effort, `p` promote, `g` run the gate, `y` / `n` answer an approval, `a` attach to the agent, `Enter` details, `Tab` next panel. Every change asks for Enter first. `--ascii` draws without box characters; `NO_COLOR` is honoured. After a daemon restart it reconnects by itself.
- **The web page** (`http://127.0.0.1:<port>/ui`) shows the same and changes nothing. The link from `rly ui` carries the operator token in its fragment; the page removes it from the address and keeps it in memory only. Treat the link like a password. After a daemon restart or a reload of the tab, get a new link. `rlyd` listens on `127.0.0.1` only; to look at it from another device, put your own authenticated proxy in front (for example `tailscale serve`), which has not been tried yet.

### 5. Coordination between agents

```
rly leases                                  # which agent is editing which symbols
rly alerts                                  # soft-lease warnings that were delivered
rly bus send "#team-decisions" "message"    # shared channels; dm:<agent> for direct messages
rly bus read --channel "#gate-events"
```

When an agent is about to edit a file that depends on a symbol another agent is changing, Relay warns it. By default this is a warning that reaches the model with the edit; set `[semantic] block_on_collision = true` in `relay.toml` to block the edit instead.

### 6. Useful settings in `relay.toml`

| Setting | Default | Meaning |
|---|---|---|
| `[verification] command`, `timeout_secs` | — , 300 | The gate's verification command and its time limit |
| `[verification] sandbox` | `auto` | `auto`: the gate confines the command on Windows; `off`: it runs as you |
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
