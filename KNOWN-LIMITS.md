# Relay (`rly`) — Known Limits and Open Fixes

State: after the Wave 4 hardening pass and the first Linux run, last updated 2026-12-24.
Everything below is known and **not fixed**. Each item names the crate that owns the fix. Remove an item when it is fixed and covered by a test.

Priority: **P1** can lose work, break the "promoted code passed the gate" promise, or blocks a platform. **P2** is wrong or confusing behaviour with a workaround. **P3** is polish or cleanup.

---

## 1. Platform

Linux was built and tested in WSL2 Ubuntu on 2026-12-24: clippy clean, 303 tests passed on three consecutive runs (Windows: 310). `rlyd` shut down cleanly on SIGINT, SIGTERM and SIGHUP there. What remains:

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 1.1 | P1 | Relay needs Git 2.38 or newer (`git merge-tree --write-tree`) and does not check. On an older Git, gate runs and promotes fail with Git's usage text. | Check the Git version in `rly init` and at daemon start; fail with a clear message. | `rly-core`, `rly-cli` |
| 1.2 | P1 | macOS has never been built or run. | Build and test on macOS or in CI. | Lead |
| 1.3 | P2 | No CI. Linux was checked by hand in WSL; nothing stops a Windows-only change from breaking it again. | Add CI for Windows, Linux and macOS (clippy and tests). | Lead |
| 1.4 | P2 | On Linux only the automated tests and signal shutdown without agents were run. Not run there: real `claude`/`agy` agents, the smoke script (PowerShell only), shutdown by signal with agents running. | Port `scripts/smoke.ps1` to a shell script; run a live agent on Linux. | QA |
| 1.5 | P2 | macOS: `killpg` may return `EPERM` when only an unreaped group leader is left, so `terminate` could report an error after a normal stop. From memory, not checked. | Check on macOS; tolerate `EPERM` in that case. | `rly-runtime` |
| 1.6 | P2 | `nohup rlyd` no longer survives closing the terminal, because the daemon handles `SIGHUP` itself. `setsid rlyd` should, untested. | Decide the intended way to run `rlyd` detached on Unix and document it (or add `rly daemon start --detach`). | `rly-daemon`, `rly-cli` |
| 1.7 | P3 | Unknown whether `agy` runs hook commands through a shell on Unix; the hook quoting assumes it does. | Check on Unix with real `agy`. | `rly-runtime` |
| 1.8 | P3 | Go files are matched case-insensitively (`.GO`), while Go tooling on Unix only accepts lowercase. | Match case-sensitively off Windows. | `rly-core`, `rly-gate` |
| 1.9 | P3 | The git calls in `rly-gate/src/ancestry.rs` were not run against a `\\?\`-prefixed repo root. | Add a test. | `rly-gate` |
| 1.10 | P3 | On Linux cargo warns that `async-trait` is an unused dependency of `rly-runtime`. | Make it a Windows-only dependency or remove it. | Lead |
| 1.11 | P3 | `cargo fmt --check` reports differences; formatting is not enforced. | Run `cargo fmt` once and add the check to CI. | Lead |

## 2. Promote and the shadow base

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 2.1 | P1 | A commit that lands on the target branch between promote's last read of the branch and its ref update can be dropped. | Add a compare-and-swap `GitPlumbing::update_ref_if(ref, new, expected_old)` and use it in promote. | `rly-core`, `rly-gate` |
| 2.2 | P2 | A follow-up change that builds on work only another promoted branch has (for example promoted to `release`, then promoting the follow-up to `main`) is refused as a conflict, and the message says the target "moved since verification", which is not what happened. | Detect this case and say which promoted branch the work depends on and how to proceed (merge that branch first). | `rly-gate` |
| 2.3 | P2 | A red re-verification is treated like any gate verdict: it prompts that workspace's worker and counts toward its self-heal attempts even when a commit on the target caused the break. A green one releases that workspace's leases. Read from code, not run through the daemon. | Give re-verification results their own kind so the daemon does not blame a worker; test through `rlyd`. | `rly-gate`, `rly-daemon` |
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
| 2.15 | P3 | `rly-gate/src/ancestry.rs` runs `git` itself (`merge-base --is-ancestor`, `rev-parse`, `merge-tree`) instead of going through `GitPlumbing`, so mocks cannot model ancestry. | Move the three queries into `rly_core::GitPlumbing`. | `rly-core`, `rly-gate` |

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
| 4.1 | P2 | If `rlyd` is killed hard between a gate rejection and saving it, that self-heal loop is not restored. Not tested. | Save the loop in the same transaction as the verdict, or rebuild it at start from the failed states in the store; add a kill test. | `rly-daemon` |
| 4.2 | P2 | Billing totals and cost per agent restart at zero when the daemon restarts; telemetry is not persisted. | Persist `AgentTelemetry` in `daemon_state`. | `rly-daemon` |
| 4.3 | P3 | `usage.utilization()` / `usage.context_tokens()` on a reported `TokenUsage` give the lifetime total until the new process reports a gauge after a handoff. Nothing in the workspace calls them that way; `AgentTelemetry.utilization` is the value to use. | Make the misleading helpers private or rename them. | `rly-core` |
| 4.4 | P3 | A soft-lease warning repeats with every edit of the file for as long as the other agent holds its lease. | Send it once per lease, then again only when the lease changes. | `rly-daemon` |
| 4.5 | P3 | Notes posted by hand to `#ast-alerts` are shown in the pre-edit context for every file. | Scope them, or expire them. | `rly-daemon` |

## 5. Telemetry accuracy

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 5.1 | P2 | `agy` never reports its context window, so utilization uses `[telemetry]` config or the 200,000 default. A wrong window means handoffs at the wrong time. | Ship known windows for common models as defaults in `[telemetry.context_windows]`. | `rly-core`, `rly-cli` |
| 5.2 | P3 | Claude Code reports its window only with the first `result`, so the default is used until the first turn ends. | Same defaults as 5.1. | `rly-core` |
| 5.3 | P3 | Tokens used by subagents are not in the counts of either CLI. | Parse subagent usage if the CLIs expose it. | `rly-runtime` |

## 6. Agents, permissions and hooks

| # | P | Limit | Fix | Owner |
|---|---|---|---|---|
| 6.1 | P1 | Headless `agy` writes files outside its workspace whatever the pre-edit hook returns. This is `agy`'s own default; Relay does not confine `agy` workers. | Run `agy` workers with `--sandbox` or a deny rule for paths outside the workspace, and verify it live (see 6.2, 6.3). | `rly-runtime` |
| 6.2 | P2 | Not proven that the warn-mode hook change makes a difference in `agy`: the test with an `ask` rule hit the quota limit and was not repeated. | Rerun the `ask`-rule test. | `rly-runtime` |
| 6.3 | P2 | `agy --sandbox` was checked only in a hand-started session, not on an agent spawned by `rlyd`. | Check live through `rlyd`. | `rly-runtime` |
| 6.4 | P2 | A headless `claude` agent cannot edit files unless started with `rly run --permission-mode`. `rly up` and the `rly_team_control spawn` MCP tool have no such option, so team blueprints cannot grant it. | Add a per-agent `permission_mode` to the team blueprint (kept opt-in). | `rly-core`, `rly-cli`, `rly-mcp` |
| 6.5 | P2 | In warn mode the `agy` pre-edit hook returns nothing, so an `agy` agent sees the alert only after its edit. | Find a way to add context before the edit in `agy` without granting permission; otherwise recommend block mode for `agy`. | `rly-mcp` |
| 6.6 | P3 | In warn mode Claude Code delivers the alert together with the edit result, not before it. Use `[semantic] block_on_collision = true` to stop the edit. Documented in `rly hook pre-edit --help` only. | Document in a README. | `rly-cli` |
| 6.7 | P3 | The Claude `args` hook form needs a real `.exe` on Windows; a `rly` shim script would not work. Hooks were tested with the `shell` setting, not on a machine without Git Bash. | Test on a machine without Git Bash. | `rly-runtime` |
| 6.8 | P3 | Workers inherit the user's global Claude Code settings, including the user's own hooks. | Decide whether Relay agents should run with isolated settings. | `rly-runtime` |
| 6.9 | P3 | Relay's session settings for `agy` replace the user's `allow` rules, so Relay copies them in; `deny` and `ask` rules stay in force. If `agy` changes this merge behaviour, the copy goes stale. | Recheck on each `agy` upgrade (verified on 1.6.3). | `rly-runtime` |
| 6.10 | P3 | A handoff to the other CLI translates only the three shared permission modes and drops any other mode with a warning. | Acceptable; document. | `rly-runtime` |

## 7. Verification gaps (not limits in the code, but things nobody has seen work)

The live two-agent run passed 21 of 21 on 2026-12-24 with one real `claude` worker (Haiku) and one real `agy` worker (`gemini-4-neon-low`), after all Wave 4 fixes.

| # | P | Gap | To close it |
|---|---|---|---|
| 7.1 | P2 | For an `agy` worker the live script cannot confirm that a soft-lease warning reached the model (no transcript check); it only confirms the alert was recorded. | Find where `agy` keeps its transcript, or have the worker echo the warning to the bus. |
| 7.2 | P2 | In the live script, the script itself writes the broken code, the no-op worker has no edit permission, and the Lead agent is registered but not spawned. It does not cover block mode, a context handoff, promote, or a restart mid-self-heal (the last two are in `scripts/smoke.ps1`, without models). | Extend the script; let a model make the breaking change. |
| 7.3 | P2 | A context-driven handoff has never been run with real CLIs, only with mocks. | Live run with a small configured window. |
| 7.4 | P3 | The gaugeless telemetry fallback is covered only in a dry-run team (`wave4_telemetry.rs`); the Slice 2 handoff tests now report a gauge. | Acceptable; noted so nobody assumes otherwise. |

## 8. Small code notes

| # | P | Note | Owner |
|---|---|---|---|
| 8.1 | P3 | `rly_core::normalize_rel_path` only strips a leading `./`; interior `//` and `/./` are handled separately in `rly-gate`'s `clean_rel_path`. Two normalizers can drift apart. | `rly-core` |
| 8.2 | P3 | State-id prefixes can be ambiguous for ids minted in the same millisecond; `rly rewind <prefix>` then fails and needs a longer prefix. The error should list the candidates. | `rly-cli` |
