# Relay (`rly`) — Known Limits and Open Fixes

State: after Wave 6 (agent token, promote configuration rule, and the review fixes), last updated 2026-12-24.
Everything below is known and **not fixed**. Each item names the crate that owns the fix. Remove an item when it is fixed and covered by a test.

Priority: **P1** can lose work, break the "promoted code passed the gate" promise, or blocks a platform. **P2** is wrong or confusing behaviour with a workaround. **P3** is polish or cleanup.

---

## 1. Platform

Linux is built and tested in WSL2 Ubuntu (clippy, the full test suite and `scripts/smoke.sh`). `rlyd` shuts down cleanly on SIGINT, SIGTERM and SIGHUP there. What remains:

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 1.2 | P1 | macOS has never been built or run. The CI workflow (`.github/workflows/ci.yml`) has a macOS job, but it has never run because nothing is pushed. | Push and fix what the macOS job finds. | Lead |
| 1.3 | P2 | CI exists for Windows, Linux and macOS (fmt, clippy, tests) but has never run. | Push; fix the workflow if it fails for its own reasons. | Lead |
| 1.4 | P2 | On Linux the automated tests, `scripts/smoke.sh` and signal shutdown without agents are run. Not run there: real `claude`/`agy` agents, shutdown by signal with agents running, `agy` confinement. | Run a live agent on Linux. | QA |
| 1.5 | P2 | macOS: `killpg` may return `EPERM` when only an unreaped group leader is left, so `terminate` could report an error after a normal stop. From memory, not checked. | Check on macOS; tolerate `EPERM` in that case. | `rly-runtime` |
| 1.6 | P2 | `nohup rlyd` no longer survives closing the terminal, because the daemon handles `SIGHUP` itself. `setsid rlyd` should, untested. | Decide the intended way to run `rlyd` detached on Unix and document it (or add `rly daemon start --detach`). | `rly-daemon`, `rly-cli` |
| 1.7 | P3 | Unknown whether `agy` runs hook commands through a shell on Unix; the hook quoting assumes it does. | Check on Unix with real `agy`. | `rly-runtime` |
| 1.8 | P3 | Go files are matched case-insensitively (`.GO`), while Go tooling on Unix only accepts lowercase. | Match case-sensitively off Windows. | `rly-core`, `rly-gate` |
| 1.9 | P3 | The git calls in `rly-gate/src/ancestry.rs` were not run against a `\\?\`-prefixed repo root. | Add a test. | `rly-gate` |

## 2. Promote and the shadow base

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 2.4 | P2 | After a re-verification for a selective promote, or for a target that lacks some promoted work, shadow-main is not moved. Later checkpoints are then verified without the target's new commits, and each one that integrates before the promote needs another refuse / gate run / promote round. With a promoted branch that stays unmerged this happens whenever the checked-out branch moves. | Design question: one shadow base per target branch, or require promoted branches to be merged. | `rly-gate` |
| 2.5 | P2 | Queued checkpoints are judged on shadow-main, so a fix that only works together with the target's new commits fails as a candidate. A conflict with the target can only be resolved by a commit on the target, not from a workspace. | Let a workspace rebase onto the target (a `rly ws sync`-style command), then re-verify. | `rly-gate`, `rly-cli` |
| 2.6 | P2 | "Verified" means any green run of that exact tree, whenever it ran and whatever verification command was configured then. | Record the command with the run and require a match with the current config. | `rly-gate` |
| 2.7 | P2 | The shadow base tracks only the last promoted commit per branch. Rebasing or amending a promoted branch, or resetting it to an earlier promote, drops that branch's work from the shadow base. | Track promoted trees, not just one commit, or detect the rewrite and say so. | `rly-gate` |
| 2.8 | P2 | A release that was squash-merged or cherry-picked into `main` and later reverted is invisible to the ancestry check, so the reverted content comes back in shadow-main. | Compare trees or patch ids instead of ancestry alone. | `rly-gate` |
| 2.9 | P2 | A promoted branch that conflicts with `HEAD` is left out of the shadow base (`HEAD` wins), so a follow-up edit of those lines is a conflict again. | Surface the conflict to the user when it is detected instead of dropping the branch silently. | `rly-gate` |
| 2.10 | P3 | While integrated work is waiting to be promoted, shadow-main is not refreshed from `HEAD`. | Covered by 2.4 / 2.5. | `rly-gate` |
| 2.11 | P3 | One re-verification request is kept per refused promote and the last one wins; a cancelled or errored attempt stays requested. | Keep requests per target; clear them explicitly. | `rly-gate` |
| 2.12 | P3 | A re-verification is listed under the newest promoted state, whose stored verification does not change, so `rly gate status` does not show a red re-verification. | Show re-verifications as their own section. | `rly-gate`, `rly-cli` |
| 2.13 | P3 | Stores created before `shadow_base_tree` existed fall back to the oldest state's run base. Not tested. | Add a migration test. | `rly-gate` |
| 2.14 | P3 | An active overlay writes an unreferenced commit on each idle sync; only `git gc` removes them. | Reuse the commit when the tree is unchanged. | `rly-gate` |
| 2.15 | P3 | `rly-gate/src/ancestry.rs` runs `git` itself (`merge-base --is-ancestor`, `rev-parse`, `merge-tree`, and since Wave 5 `core.ignorecase`, branch-name lookup and `worktree list`) instead of going through `GitPlumbing`, so mocks cannot model them. | Move the queries into `rly_core::GitPlumbing`. | `rly-core`, `rly-gate` |
| 2.16 | P2 | Two `rly` processes running the gate or promote with **no daemon** can race on `refs/relay/shadow/main` and share `.relay/shadow`. Inside `rlyd` the verifier lock serialises them. | A cross-process lock on the shadow workspace. | `rly-gate` |
| 2.17 | P3 | Promote refuses a tree that changes `relay.toml`, anything under `.relay/teams/`, or `.relay` itself, unless `--allow-config-change` is given (Wave 6). What the check does not see: a change of file mode only (a regular file turned into a link with the same bytes), and a change behind a link when `relay.toml` or `.relay/teams` is itself a link to another place in the repository. The commit body is still the agent's `intent` as written, so a line that looks like a trailer can stand there (the real trailer block is cleaned). | A `GitPlumbing` query for changed paths by object id and mode. | `rly-core`, `rly-gate` |
| 2.18 | P3 | When a promote moves the branch but cannot update the checkout (local changes to the same files, or a locked index) it reports `CheckoutNotSynced` and leaves the working tree as it was; the user brings it in line by hand. Intended, but there is no `rly` command for it. | A `rly sync`-style command, or retry the sync on the next promote. | `rly-gate`, `rly-cli` |

## 3. Shadow Gate verification

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 3.1 | P2 | A process that leaves the verifier's process tree is not killed: Unix `setsid`, or on Windows one spawned before the Job Object is assigned. The run still ends, its later output is lost, and one reader thread stays until the pipe closes. | Windows: create the child suspended, assign the job, then resume. Unix: document, or use a cgroup / subreaper on Linux. | `rly-gate` |
| 3.2 | P3 | A run can exceed `timeout_secs` by the reap wait (up to 2 s on Windows, about 100 ms on Unix) plus a 1 s output drain. | Document in `relay.toml` comments, or count it inside the timeout. | `rly-gate` |
| 3.3 | P3 | Whatever the verification command leaves running is killed when its shell exits; a command that needs background work must wait for it itself. Intended, but not documented for users. | Document next to `[verification] command`. | `rly-cli` |
| 3.4 | P3 | Not run live: the background-child repro through `rlyd`, and a daemon shutdown while such a command runs. | Add to the smoke script. | QA |

## 4. Daemon state and self-heal

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 4.3 | P3 | `usage.utilization()` / `usage.context_tokens()` on a reported `TokenUsage` give the lifetime total until the new process reports a gauge after a handoff. Nothing in the workspace calls them that way; `AgentTelemetry.utilization` is the value to use. | Make the misleading helpers private or rename them. | `rly-core` |
| 4.4 | P3 | A soft-lease warning repeats with every edit of the file for as long as the other agent holds its lease. | Send it once per lease, then again only when the lease changes. | `rly-daemon` |
| 4.5 | P3 | Notes posted by hand to `#ast-alerts` are shown in the pre-edit context for every file. | Scope them, or expire them. | `rly-daemon` |

## 5. Telemetry accuracy

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 5.1 | P2 | `agy` never reports its context window, so utilization uses `[telemetry]` config or the 200,000 default. A wrong window means handoffs at the wrong time. | Ship known windows for common models as defaults in `[telemetry.context_windows]`. | `rly-core`, `rly-cli` |
| 5.2 | P3 | Claude Code reports its window only with the first `result`, so the default is used until the first turn ends. | Same defaults as 5.1. | `rly-core` |
| 5.3 | P3 | Tokens used by subagents are not in the counts of either CLI. | Parse subagent usage if the CLIs expose it. | `rly-runtime` |
| 5.4 | P3 | An agent whose fresh session is already at 80% or more of its `compact_at` is handed off for context once; the daemon then turns automatic context handoff off for it and says so in `#handoffs` (Wave 6; before, it was respawned without end, seen live). The switch is kept in memory only, is not shown in telemetry or the TUI, and after a person's `rly handoff` one more automatic handoff and message follow. For the first turn on a model after `rlyd` starts, utilization is computed with the default window until the CLI reports its own. | An `AgentTelemetry` field for the switch; show it in `rly daemon status` and the TUI. | `rly-core`, `rly-daemon` |

## 6. Agents, permissions and hooks

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 6.1 | P1 | `agy` confinement (on by default since Wave 5) **stops accidents, not a hostile model.** Checked live on Windows 11 only. It does not hold: (a) for code the agent writes and the `[verification] command` then runs, since that command may leave the sandbox (as the Shadow Gate itself runs it unconfined); (b) for `agy` in PTY mode, which gets no Relay settings; (c) for MCP servers the user's own `agy` allow rules permit; (d) on Linux and macOS, unchecked, and on POSIX `agy` matches command rules by prefix, so the verification exception also releases appended arguments; (e) on Windows older than 11 24H2, where `agy` has no terminal sandbox (commands are expected to be refused; file edits stay confined). | Run agent-written code in a sandbox of Relay's own (container or OS sandbox) for both the gate and the agents; check Linux and macOS live. | `rly-runtime`, `rly-gate` |
| 6.2 | P2 | Not proven that the warn-mode hook change makes a difference in `agy`: the test with an `ask` rule hit the quota limit and was not repeated. | Rerun the `ask`-rule test. | `rly-runtime` |
| 6.3 | P2 | A confined `agy` agent can do less: sandboxed commands have no network, and a command that would need to leave the sandbox is refused and **ends the turn**. A verification command containing shell operators or wildcards (`&&`, `\|`, `*`, parentheses ...) gets no sandbox exception and runs sandboxed, where `cargo build` cannot link on Windows. `RLY_AGY_CONFINE=off` in the daemon's environment turns confinement off. | A `relay.toml` setting for the opt-out and for extra commands that may leave the sandbox. | `rly-core`, `rly-runtime` |
| 6.4 | P2 | Confined `agy` workers cannot edit a project's own agent-configuration folders (`.agents`, `.agent`, `_agents`, `_agent`, `.gemini`, `.claude`, and `.mcp.json`) in their workspace; Relay makes them read-only for the agent, with an empty placeholder folder where the project has none, so that a planted hook, plugin or MCP server cannot run after a handoff (reproduced live before the fix). **Not guarded:** a `.claude/skills` folder planted in a subfolder of the workspace, which a later `claude` session in that workspace may load; no rule covers every depth. A whole `agy` to `claude` handoff through `rlyd` was run once (Wave 6, Windows, `rly compute`): the `claude` successor started in the same workspace and read the file its predecessor wrote; see 6.20 for what it could not do. A guard folder that held only tracked files can disappear on a rewind and be recreated by a running agent until its next spawn. A committed `.gemini/config.json` with `personal_customization_dir` names a folder that is not guarded. Nothing sweeps a workspace for files planted by an unconfined or PTY-mode agent. | Sweep at spawn; guard configured extra folders. | `rly-runtime` |
| 6.5 | P2 | In warn mode the `agy` pre-edit hook returns nothing, so an `agy` agent sees the alert only after its edit. | Find a way to add context before the edit in `agy` without granting permission; otherwise recommend block mode for `agy`. | `rly-mcp` |
| 6.6 | P3 | In warn mode Claude Code delivers the alert together with the edit result, not before it. Use `[semantic] block_on_collision = true` to stop the edit. Documented in `rly hook pre-edit --help` only. | Document in a README. | `rly-cli` |
| 6.7 | P3 | The Claude `args` hook form needs a real `.exe` on Windows; a `rly` shim script would not work. Hooks were tested with the `shell` setting, not on a machine without Git Bash. | Test on a machine without Git Bash. | `rly-runtime` |
| 6.8 | P3 | Workers inherit the user's global Claude Code settings, including the user's own hooks. | Decide whether Relay agents should run with isolated settings. | `rly-runtime` |
| 6.9 | P3 | Relay's session settings for `agy` replace the user's `allow` rules, so Relay copies them in; `deny` and `ask` rules stay in force. If `agy` changes this merge behaviour, the copy goes stale. | Recheck on each `agy` upgrade (verified on 1.6.3). | `rly-runtime` |
| 6.10 | P3 | A handoff to the other CLI translates only the three shared permission modes and drops any other mode with a warning. | Acceptable; document. | `rly-runtime` |
| 6.11 | P1 | **The agent token (Wave 6) stops accidents and confined agents' own tools, not a hostile agent.** `.relay/daemon.json` now holds a limited agent token; the operator token is in a file under the user profile (`%LOCALAPPDATA%\relay\operator`, or `~/.local/state/relay/operator`). Ways around it that remain: (a) an unconfined agent (`claude`, any CLI in PTY mode, other CLIs) runs as the user and can read the operator file, or simply run `rly promote` or `rly ui` itself; the deny rules Relay gives `claude` cover its file tools and shell lines that spell the folder, not a program that opens the file, and they have not been run against `claude`; (b) code a confined `agy` agent writes is run outside the sandbox by the verification command (6.1 a) and can read the file; (c) **in autonomous mode** any agent may start an allowlisted CLI through `team/control` without an approval, so a confined `agy` agent can start an unconfined `claude` worker with a prompt of its choice (there is no limit on how many); (d) whoever can write `.relay/daemon.json` can point `rly` at a false daemon: the real token does not leak, but the operator sees false data. | Per-agent tokens; approval (or a count limit) for agent-started workers in autonomous mode; run the gate's command sandboxed (6.1). | `rly-daemon`, `rly-runtime` |
| 6.14 | P1 | **A checkpoint follows a Windows junction** and stores what is behind it (`git add -A`). An agent that can create a junction to the operator folder, checkpoint, remove the junction and rewind gets the operator file as an ordinary file in its workspace; the daemon does the reading, outside any sandbox. Reproduced with plain Git commands, not with a live agent; not checked whether `agy`'s sandbox lets an agent create the junction. | Leave junctions and links that point outside the workspace out of a snapshot, or refuse the checkpoint. | `rly-core` |
| 6.15 | P2 | All agents share one agent token, so an agent's name in a request is its own claim. With it any agent can: rewind any workspace (uncheckpointed work there is lost), release another agent's leases, pause any agent through `team/control`, hand off another *running* agent with a new objective, post on the bus under another agent's name (only Relay's own names are protected), and read pending approvals in `GET /status`. In supervised mode handoffs and escalations show their texts in the approval and say that an agent asked. | Per-agent tokens checked against the agent named in the request. | `rly-daemon`, `rly-mcp` |
| 6.16 | P2 | A user's own `agy` allow rule `read_file(*)`, which Relay copies into the session (6.9), lets a confined `agy` agent read the whole user profile. Relay adds deny rules for the operator folder only. `%TEMP%` is readable and writable by confined agents in any case. Seen live on Windows, `agy` 1.6.4. | Do not copy allow rules that reach outside the workspace, or warn at start. | `rly-runtime` |
| 6.17 | P2 | A fork or spawn whose name differs from an existing one only in case (`Worker-1`, `worker-1`) is a new workspace to the store but the same folder on Windows and macOS. Read, not reproduced. Older than Wave 6. | Compare names without case before creating the workspace. | `rly-core`, `rly-daemon` |
| 6.18 | P3 | The operator file: an operator folder that exists already keeps its permissions (only the file is restricted); on Windows the `icacls` result is ignored, as for `daemon.json`; closing the console instead of Ctrl+C leaves the file until the next `rlyd` start reaps it (its token is dead by then); reaping goes by pid, so the folder must not be shared between machines or containers. A second `rlyd` on one repository overwrites the first one's `daemon.json` (older than Wave 6). The operator folder that `DaemonConfig.operator_dir` names does not reach the deny rules in `rly-runtime`, which always use the default one (only tests set it). | Pass the folder through `SpawnConfig`; refuse a second daemon. | `rly-daemon`, `rly-runtime` |
| 6.19 | P3 | After a crash and a reboot another program can have the pid in `daemon.json`; `rly` commands then stop with an error that names the file to delete, instead of working without a daemon. An `rlyd` from before Wave 6 cannot be stopped with `rly daemon stop` (it wrote no operator token): end the process by its pid. | Acceptable; documented. | `rly-mcp` |
| 6.20 | P2 | **After a switch from `agy` to `claude` the worker cannot edit files** unless its blueprint entry has a `permission_mode`: `agy` edits without one, a headless `claude` does not, and `rly compute` has no option to give one. Seen live: the successor read the workspace and its `Write` was refused. Not tried: whether a blueprint `permission_mode` is applied to the successor. | `--permission-mode` on `rly compute` (and in the compute request), and a test that the blueprint mode survives a switch. | `rly-core`, `rly-daemon`, `rly-cli` |
| 6.12 | P3 | `POST /agents/spawn` and `/teams/up` still run inside the request, so a client that disconnects can cut them short (handoff, compute switch and approvals no longer can). | Detach them like handoffs. | `rly-daemon` |
| 6.13 | P3 | The MCP `rly_team_control` spawn tool grants only `accept-edits` and `plan`; `auto` can be set only by a person (`rly run --permission-mode`, the team blueprint). Intended; listed so nobody widens it by accident. | Keep, unless the user decides otherwise. | `rly-mcp` |

## 7. Verification gaps (not limits in the code, but things nobody has seen work)

The live two-agent run (`scripts\live-two-agent.ps1 -CheckoutCli agy`) passed 21 of 21 on 2026-12-24 on the Wave 6 tree, with one real `claude` worker (Haiku) and one real, confined `agy` worker (`gemini-4-neon-low`), each side using its own token. In a second live run the same day a real `claude` worker was refused the operator folder by its Read tool, by `cat` in Bash and by `Get-Content` in PowerShell.

| # | P | Gap | To close it |
|---|---|---|---|
| 7.1 | P2 | For an `agy` worker the live script cannot confirm that a soft-lease warning reached the model (no transcript check); it only confirms the alert was recorded. | Find where `agy` keeps its transcript, or have the worker echo the warning to the bus. |
| 7.2 | P2 | In the live script, the script itself writes the broken code, the no-op worker has no edit permission, and the Lead agent is registered but not spawned. It does not cover block mode, a context handoff, promote, or a restart mid-self-heal (the last two are in `scripts/smoke.ps1`, without models). | Extend the script; let a model make the breaking change. |
| 7.3 | P2 | A context-driven handoff was run once with a real `claude` worker (Wave 6, a blueprint with a very low `compact_at`): the daemon handed the agent off and the successor resumed from the brief. The run was not scripted, covered `claude` only, and did not check what the successor knew beyond its brief. | Add a scenario to the live script, with `agy` too. |
| 7.4 | P3 | The gaugeless telemetry fallback is covered only in a dry-run team (`wave4_telemetry.rs`); the Slice 2 handoff tests now report a gauge. | Acceptable; noted so nobody assumes otherwise. |

## 8. Small code notes

| # | P | Note | Owner |
|---|---|---|---|
| 8.1 | P3 | `rly_core::normalize_rel_path` only strips a leading `./`; interior `//` and `/./` are handled separately in `rly-gate`'s `clean_rel_path`. Two normalizers can drift apart. | `rly-core` |
| 8.2 | P3 | State-id prefixes can be ambiguous for ids minted in the same millisecond; `rly rewind <prefix>` then fails and needs a longer prefix. The error should list the candidates. | `rly-cli` |

## 9. Operator surfaces (`rly tui`, the web page)

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 9.2 | P2 | The web page is read-only and `rlyd` binds only to `127.0.0.1`. Remote use means putting your own proxy in front (for example `tailscale serve`); `wss:` behind such a proxy has not been run. | Run it behind `tailscale serve`; decide on control actions from the browser. | Lead |
| 9.3 | P2 | After an `rlyd` restart, and after a reload of the tab, the page needs a new link (`rly ui`): the token changes with the daemon, and the page keeps it in memory only. The TUI reconnects by itself. | Acceptable; documented. | - |
| 9.4 | P3 | `rly ui --open` on Linux opens the bare URL and prints the tokened link to paste, because sandboxed (Snap, Flatpak) browsers cannot read a private file. On Windows and macOS it opens a private redirect file beside the operator file (not in the temporary folder, which confined agents can read) and deletes it after 15 s; if `.html` files open in an editor there, the editor shows the link. Tried with a headless Chromium on Windows; not with the default browser through the shell, Firefox, or on macOS, where the file is in a hidden folder. | - | `rly-cli` |
| 9.5 | P3 | Alerts and per-agent activity in the page, and activity in the TUI, show only what arrived since it was opened. | Add both to the dashboard snapshot. | `rly-core`, `rly-daemon` |
| 9.6 | P3 | A gate run that ends in an error sends no event after `GateRunStarted`; clients learn that the gate is idle from the next snapshot (at most 5 s later). | Send a `GateRunFailed` event. | `rly-core`, `rly-daemon` |
| 9.7 | P3 | TUI on Windows: crossterm reports no paste event, so a paste is recognised by its burst of keys; a paste of one to three characters counts as typing (a lone `a` would attach). A keyboard repeat delay above 800 ms could confirm the compute form with a held Enter. | - | `rly-cli` |
| 9.8 | P3 | `h` and `e` in the TUI use the 30 s request timeout: a slower handoff shows an error although the daemon finishes it; the next refresh shows the real state. | Poll for the outcome instead of waiting on the request. | `rly-cli` |
| 9.9 | P3 | Nobody has judged either surface by eye for colour and readability on a real terminal or phone; the page has not been opened in Firefox or Safari or with a screen reader. | A person looks at it. | Lead |
