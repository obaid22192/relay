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

Expected on Windows: no differences, no warnings, 692 tests passed, 0 failed. On a machine with little memory add `-j 3`. The suites start real `rlyd` processes on random local ports and stop them again; they use mock CLIs, never the real `claude` or `agy`.

### Live smoke test (Windows, no model tokens)

```
cargo build --workspace
powershell -ExecutionPolicy Bypass -File scripts\smoke.ps1
```

The script plays two workers itself against a real daemon in a temporary repo. It checks soft leases, hook warnings, the automatic gate failure, self-heal across a daemon restart, and promote. It prints one `CHECK` line per assertion and `Summary: 16 of 16 checks passed`; the exit code is 1 if any check fails.

### Live two-agent run (Windows, spends real model tokens)

```
powershell -ExecutionPolicy Bypass -File scripts\live-two-agent.ps1
powershell -ExecutionPolicy Bypass -File scripts\live-two-agent.ps1 -CheckoutCli agy
```

The first form uses two `claude` workers on Haiku; the second runs one worker on `agy` (`gemini-4-neon-low`). Each run takes a few minutes, prints `[PASS]`/`[FAIL]` per assertion, stops everything it started and leaves its temp repos for inspection. Last results: 21 of 21 with `-CheckoutCli agy` (2026-12-31).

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

Expected: no warnings, more than 640 tests passed, 0 failed (a few tests are Windows-only). The smoke test for Linux and macOS is `sh scripts/smoke.sh` (same 16 checks as the PowerShell one; it needs `curl`; it builds the binaries, or takes a folder that holds them as its argument).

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

**When the branch moved on: `rly ws sync <ws> [--onto <branch>]`.** It merges the commits of the branch (by default the one `rly promote` commits to) into the workspace, three-way, and records one checkpoint that is not queued for the gate. Files that both sides changed are left with conflict markers and listed; resolve them, then `rly checkpoint --ready`. It refuses while the workspace has edits that no checkpoint holds, or an ignored file or folder where the branch has something. An agent may sync its own workspace. Do not edit the workspace while a sync runs: an edit made in that moment can be overwritten.

**When a promote could not update your checkout: `rly sync`.** `rly promote` then says `CheckoutNotSynced` (local changes to the same files, or a locked index) and leaves your files as they were; `rly sync` brings the checkout in line once the cause is gone, and the next promote tries the same first.

**`rly gate run --forget-reverify`** drops the re-verifications that refused promotes asked for (one per target branch and workspace), without running anything.

**Promote does not take changes to Relay's own configuration silently.** If the verified result changes `relay.toml` or a team blueprint under `.relay/teams/`, `rly promote` refuses, lists the paths and prints a `git diff` command to review them; `rly promote --allow-config-change` then lands it.

**Promote commits only what the gate verified.** A green run counts only if it ran the verification command that `relay.toml` names now: after you edit the command, `rly promote` refuses once and asks for `rly gate run`. If the target branch received commits after the gate ran, `rly promote` refuses and changes nothing; run `rly gate run` (it re-verifies on top of the branch) and then the same `rly promote` again. A commit that lands on the branch during the promote itself is never dropped: the promote is refused the same way. When promoting onto the checked-out branch, files you edited meanwhile are not overwritten; if they are in the way, the branch still moves and promote tells you how to bring the checkout in line. The Git commands Relay runs on your repository run none of your Git hooks (`post-index-change`, `reference-transaction`) and no `fsmonitor` program, so that a hook file in a promoted tree is not run by Relay (a `reference-transaction` hook of yours that guards a branch does not stop a promote either); your own Git commands run them as before, and that includes a hook file a promote has just brought in (`KNOWN-LIMITS.md` 6.23). `--branch <name>` promotes to another branch, `--ws <name>` promotes one workspace's work. `rly gate status` says when work promoted to another branch is left out of what new checkpoints are verified against (the branch was rebased or deleted, or conflicts with the checked-out one).

### 3. Run agents through the daemon

```
rly daemon serve --port 7501          # foreground; `rly up --team <name>` starts one in the background
rly run --cli claude --model haiku --name worker-a --permission-mode accept-edits "your task"
rly run --cli agy --model gemini-4-neon-low --name worker-b "your task"
rly daemon status                     # agents, context use, cost, pending approvals
rly daemon stop
```

`rly up --team <name>` starts `rlyd` in the background and keeps its output in `.relay\rlyd.log` (Relay keeps the file out of Git); on Linux and macOS that daemon survives closing the terminal. One repository has one daemon: a second `rlyd` is refused and names the pid and port of the first.

- A headless `claude` agent **cannot edit files** unless you give it a permission mode (`accept-edits`, `auto` or `plan`): `--permission-mode` on `rly run`, or `permission_mode = "accept-edits"` in that agent's table of a team blueprint. Relay passes none by itself. A Lead agent that spawns workers through Relay's MCP tool can give them `accept-edits` or `plan`, never `auto`, and can only start `claude` or `agy`.
- `agy` agents edit without that option. Relay **confines them to their workspace** by default (session settings plus `agy`'s terminal sandbox): they cannot write outside it, their commands run without network, and a command that would have to leave the sandbox is refused and ends the turn. The one exception is the exact `[verification] command`, which may run outside the sandbox when it contains no shell operators or wildcards. The folders `.agents`, `.agent`, `_agents`, `_agent`, `.gemini` and `.claude` and the file `.mcp.json` in an `agy` workspace are read-only for the agent (where the project has none, Relay creates an empty placeholder folder of that name, which checkpoints ignore), so `agy` workers cannot edit a project's own agent configuration. `confine = false` in the `[agents.agy]` table of `relay.toml` (or `RLY_AGY_CONFINE=off` in the daemon's environment) turns all of this off; `sandbox_exempt = ["cargo build"]` in the same table names more commands that may leave the sandbox, each exactly as written, without shell operators or wildcards. Neither setting has been tried with a real `agy` yet.
- **This confinement stops accidents, not a hostile model.** Code an agent writes is run unconfined when the agent itself runs the verification command, and an unconfined agent running as your user can read the operator token (see "Tokens" below). Checked live on Windows 11 only. See `KNOWN-LIMITS.md` 6.1, 6.3, 6.4, 6.11 and 6.14.
- **The Shadow Gate runs the verification command in a sandbox on Windows** (low integrity): it cannot read Relay's token files and writes only the shadow workspace, a temp folder and caches of its own under `.relay\`. The first run is therefore a cold build, and dependencies must be there already (`cargo fetch`). A command that needs Git for Windows' `sh` or `bash`, or writes under your profile, fails with a hint; `sandbox = "off"` in the `[verification]` table of `relay.toml` turns the sandbox off. On Linux and macOS the command runs as you. `KNOWN-LIMITS.md` 6.21 has what it does and does not stop.
- With the daemon running, a `--ready` checkpoint triggers the gate automatically. A failed change is sent back to its agent with the diagnostic, up to `[gate] max_self_heal_attempts` times, then escalated to the lead. Watch it with `rly gate heal`.
- Agents get Relay's MCP tools (bus, checkpoint, team control) and edit hooks automatically for the session; nothing is written to your global Claude Code or Antigravity config.
- **Tokens.** Each agent that `rlyd` starts gets a token of its own, which its MCP tools, hooks and `rly` commands use: bus, checkpoints, rewind, leases and alerts for its own workspace and under its own name, a fork, an unforced handoff of itself (a Lead: of any running agent), and team control within limits (only `claude` or `agy`, no own binary, environment or extra arguments, never under the name of a running agent). The token in `.relay/daemon.json` only reads. Everything else needs the *operator token*, which `rlyd` keeps in a file outside the repository (`%LOCALAPPDATA%\relay\operator` on Windows, `~/.local/state/relay/operator` elsewhere, or `RLY_OPERATOR_DIR`) and which every `rly` command you run reads by itself: spawning, stopping and prompting agents, approvals, promote, the gate, the TUI and the web page. An agent that asks for more gets a refusal that says which token it needs. In a supervised team (`mode = "supervised"` in the blueprint's `[team]` table) an agent's spawn, escalation or handoff waits for your approval. In an autonomous team it does not, with one exception: a confined agent (`agy`) that asks for an unconfined one (`claude`), or hands one off with instructions of its own, waits for you. In every mode two more things wait for you: a pinned message or a post to `#team-decisions` from a Worker or from a confined agent (the agent's tool answers `approval_required`; only you and an unconfined Lead pin directly; such a pin has at most 400 characters, so that you see all of what you approve), and a spawn that an agent asks for while `[team] max_agents` agents are running or being started (default 8). A Worker forks only its own workspace and rewinds it only to its own states or the ones it was forked from, and a direct channel (`dm:<agent>`) is read by that agent and by you only. This protects against accidents and confined agents, not against a hostile unconfined one: `KNOWN-LIMITS.md` 6.11 and 6.15.
- Upgrading: stop a daemon from an older build before you install this one (`rly daemon stop` of the new build cannot stop it; end the process instead).

Teams: `rly team` lists and creates blueprints in `.relay\teams\*.toml`; `rly up --team <name>` boots one. Commit a new blueprint before you promote onto the checked-out branch: promote refuses a dirty working tree. `rly handoff <agent>` and `rly compute <agent> ...` restart an agent with a fresh context or a different model, carrying a handoff brief. `rly compute` takes `--permission-mode` like `rly run`; without it the agent keeps its blueprint's mode, else its present one, in the new CLI's words. A switch to the other CLI carries over only the permission modes both CLIs have; any other mode is dropped with a warning.

### 4. Watch and steer: `rly tui` and the web page

```
rly tui                 # live dashboard in the terminal; `?` lists the keys, `q` quits
rly tui --snapshot      # print one frame as text and exit (for scripts and bug reports)
rly ui                  # print the link to the read-only web page; --open opens it
```

Both need a running daemon and read everything from it.

Without the TUI: `rly approvals` lists what waits for you (a Worker's pin, a spawn past `[team] max_agents`, a handoff or switch in supervised mode), and `rly approvals approve <id>` or `reject <id>` answers one; the start of the id is enough. `rly handoff`, `rly compute` and `rly approvals approve` wait for the outcome, up to 10 minutes, and say what they wait for. `rly compute` without `--effort` keeps the agent's effort.

- **`rly tui`** shows the agents with their context gauges, tokens and cost, the state history as a graph, the Shadow Gate queue, pending approvals and soft-lease alerts. Keys: `h` hand off the selected agent, `e` switch its CLI, model or effort, `p` promote, `g` run the gate, `y` / `n` answer an approval, `a` attach to the agent, `Enter` details, `Tab` next panel. Every change asks for Enter first. `--ascii` draws without box characters; `NO_COLOR` is honoured. After a daemon restart it reconnects by itself.
- **The web page** (`http://127.0.0.1:<port>/ui`) shows the same and changes nothing. The link from `rly ui` carries the operator token in its fragment; the page removes it from the address and keeps it in memory only. Treat the link like a password. After a daemon restart or a reload of the tab, get a new link. `rlyd` listens on `127.0.0.1` only; to look at it from another device, put your own authenticated proxy in front (for example `tailscale serve`), which has not been tried yet.

### 5. Coordination between agents

```
rly leases                                  # which agent is editing which symbols
rly alerts                                  # soft-lease warnings that were delivered
rly bus send "#team-decisions" "message"    # shared channels; dm:<agent> for direct messages
rly bus read --channel "#gate-events"
```

When an agent is about to edit a file that depends on a symbol another agent is changing, Relay warns it. By default this is a warning: Claude Code gets it together with the result of the edit, not before it, and an `agy` agent sees it only after its edit. Set `[semantic] block_on_collision = true` in `relay.toml` to block the edit instead; use that with `agy`.

Messages on `#team-decisions` and pinned messages go into the prompt of every new agent process as rules. You and an unconfined Lead post them directly; from any other agent they wait for your approval and are posted as written, under the agent's name, once you approve. `rly daemon status` lists what waits; answer in `rly tui` with `y` or `n` (there is no `rly` command for it yet).

### 6. Useful settings in `relay.toml`

| Setting | Default | Meaning |
|---|---|---|
| `[verification] command`, `timeout_secs` | — , 300 | The gate's verification command and its time limit |
| `[verification] sandbox` | `auto` | `auto`: the gate confines the command on Windows; `off`: it runs as you |
| `[semantic] block_on_collision` | `false` | Block edits on a soft-lease collision instead of warning |
| `[gate] auto_run`, `self_heal`, `max_self_heal_attempts` | `true`, `true`, 3 | Automatic gate runs and the fix loop |
| `[team] max_agents` | 8 | With this many agents running, a spawn that an agent asks for waits for your approval; `0`: no limit. Your own spawns are never held |
| `[agents] guard` | none | More file or folder names, besides the agent-configuration names Relay knows (`.claude`, `.gemini`, `.agents`, `.mcp.json`, ...), that a spawn moves out of a workspace to `.relay/quarantine/<agent>/` when they stand below the top level and the project does not have them |
| `[agents.agy] confine`, `sandbox_exempt` | `true`, empty | Confine `agy` agents to their workspace; more commands that may leave `agy`'s terminal sandbox |
| `[telemetry] default_context_window` | 200000 | Context window for CLIs that do not report one |
| `[telemetry.context_windows]` | empty | Window per model id or prefix, e.g. `"gemini-4" = 1000000` |

Set the context window for `agy` models here: `agy` does not report one, and context-driven handoffs depend on it.

## Where things are

- `.relay\relay.db` — state history, leases, daemon state (not committed)
- `.relay\rlyd.log` — the output of a daemon started by `rly up` (not committed)
- `.relay\workspaces\<name>` — agent workspaces; `.relay\shadow` — the gate's merge workspace
- `refs/relay/*` — Relay's Git refs; your branches are only touched by `rly promote`
- `crates\` — `rly-core`, `rly-gate`, `rly-runtime`, `rly-daemon`, `rly-mcp`, `rly-cli`

## Licence

Apache-2.0, see `LICENSE`.
