# Team: Relay (`rly`)

The lead reads this file first (the `team-lead` skill). Keep it current when the team changes.

## Roster

herdr workspace `w5`: the lead is in pane `w5:p1`, and the workers are in tab `w5:t3`.
Never touch workspace `w1` (`myelin`) or `w6` (`devvetted`), and never close a pane you did not create.

| Worker | Role | Harness and model | Start args | Worktree | Port | Pane |
|---|---|---|---|---|---|---|
| `gate-semantic` | `rly-daemon`; reviewer of the merged result | Claude Code, Opus 5.6, effort xhigh | `--model claude-opus-5-6` | main checkout (shared) | — | `w5:p7` |
| `cli-tui` | `rly-cli`, `rly-mcp`, operator surfaces | Claude Code, Opus 5.6, effort high | `--model claude-opus-5-6` | main checkout (shared) | — | `w5:p8` |
| `vcs-core` | `rly-gate`, `rly-runtime` | Claude Code, Sonnet 5.6, effort high | `--model claude-sonnet-5-6` | main checkout (shared) | — | `w5:p6` |
| `qa-verifier` | integration tests, scripts, Linux run | Claude Code, Sonnet 5.6, effort high | `--model claude-sonnet-5-6` | main checkout (shared) | — | `w5:p9` |

**This project does not use worktrees.** All workers share the main checkout and one `target/`
(the machine has 16 GB shared with another project; four `target/` folders do not fit). The rule
that replaces worktrees: one owner per path, set per wave in `PLAN-WAVE<n>.md`, and workers never
commit. The skill's merge step (step 5) therefore does not apply; the lead reviews `git diff`
per owned path instead.

Antigravity (`agy`) was used for `vcs-core` and `qa-verifier` until it ran out of quota in Wave 4.
Run `agy usage` before putting anyone back on it. Never buy credits.

## Team folder and lead-only files

- Team folder (gitignored): `C:\Users\obaid\Documents\Projects\relay\.team\` — `RULES.md` (the
  onboarding rules every worker reads), `inbox/<name>.md`, `outbox/<name>.md`, `snapshot.sh`.
- Main branch: `main`. `integration` is used only for the lead's baseline snapshots
  (`sh .team/snapshot.sh "<message>"`); it never touches `main`.
- Lead-only files: every `Cargo.toml`, `Cargo.lock`, `crates/rly-core/**`, `.github/**`,
  `README.md`, `KNOWN-LIMITS.md`, `PLAN-WAVE*.md`, `HANDOFF-LEAD.md` (gitignored).

## Commands

- Format: `cargo fmt --all -- --check`
- Lint: `cargo clippy --workspace --all-targets --offline -- -D warnings`
- Test: `cargo test --workspace --offline` (workers: `-p <crate>`)
- Linux (WSL2 Ubuntu), from Git Bash:
  `MSYS_NO_PATHCONV=1 wsl -e bash -lc '. ~/.cargo/env; export PATH=$HOME/gitenv/bin:$PATH; cd ~/relay; git pull -q; cargo test --workspace'`.
  For uncommitted work, `git diff > patch` on Windows and `git apply` it in `~/relay`.
- Smoke: `scripts\smoke.ps1`. Live two-agent run: `scripts\live-two-agent.ps1 -CheckoutCli agy`.

## Checks

- The lead runs the full suites, the smoke script, the live two-agent run and the hands-on check of
  `rly tui`. Workers run only their own crate and keep heavy loops sequential.
- "Green" needs three consecutive full runs; anything touching the daemon, the watcher or
  processes is looped 10 times by its owner.
- Any script that starts `rlyd.exe` must stop it in the same run; copy binaries out of
  `target\debug` first.
- Never set `DaemonConfig.team` in a test without mock CLI overrides (it starts the real CLIs).

## Machine notes

- Send slash commands from Git Bash as `MSYS_NO_PATHCONV=1 herdr agent prompt <name> "/clear"`.
- In PowerShell 5.1 quote `'--'` for `herdr agent start`, and never embed double quotes in a
  `herdr agent prompt`; put long instructions in a file and send its path.
- Python scripts that edit sources must open files with `encoding='utf-8', newline=''`. The
  default Windows code page fails on non-ASCII text, and a failed write leaves the file empty.
- Claude Code stops background shells when memory runs low.
- `cargo metadata --offline` fails on this machine (it wants crates for other platforms); check a manifest change with `cargo check --offline` instead.
- Never build an altered copy of a crate into the shared `target/`: cargo gives it the same file name as the real one. Use `CARGO_TARGET_DIR` in the scratch folder.
- A `tar` copy into WSL keeps Windows file times, so cargo there can keep a stale build; `touch` the changed files.
- A long PowerShell line pasted by the user can wrap and run in two parts; give short lines.
- In WSL a non-login shell finds Git 2.25, which Relay refuses; put `$HOME/gitenv/bin` first on `PATH`.
- CI after a push: `gh run list --repo obaid22192/relay --limit 1`, then
  `gh run view <id> --repo obaid22192/relay --log-failed` (only once every job has finished; the
  Windows job takes about ten minutes). The run uses `--no-fail-fast`, so one run lists every failure.
- The CI runners differ from this machine: the Windows one sets `core.autocrlf=true` (the workflow
  turns it off) and runs as an administrator (new files also list SYSTEM and Administrators); all
  three are slow enough that a test must wait for the file watcher, never assert on it at once.

## Docs to keep current, and project rules

- `README.md` (build, test, use), `KNOWN-LIMITS.md` (remove an item only when it is fixed and
  covered by a test), `PLAN-WAVE<n>.md`, and `HANDOFF-LEAD.md` for the next wave.
- The repository is public (`origin`). Push only when the user says so. Commit only when the user asks.
- Crate DAG stays acyclic: `rly-core` → none; `rly-gate` → core; `rly-runtime` → core;
  `rly-daemon` → core, gate, runtime; `rly-mcp` → core, runtime; `rly-cli` → all.

## Notes from Wave 7 (2026-12-25)

- Claude Code stops background shells when memory is low, also a plain `sleep` loop. Wait in the foreground, or expect to restart the waiter. A worker's long cargo run in the background can be stopped the same way.
- Windows Defender quarantined a test program copied out of `target\debug` (`slice3_e2e_self_heal.exe`, twice). Run tests through `cargo test` or from `target\debug`; copy only `rly.exe` and `rlyd.exe`.
- Claude Code's shells set `NoDefaultCurrentDirectoryInExePath=1`, which hides a class of Windows bugs (a program found through the current folder). A test for such a bug must unset it.
- The Windows Clippy run cannot show dead code that only Linux and macOS have: run Clippy in WSL before calling a wave done. Use a new clone there (`~/relay-w7qa`); `~/relay` has old uncommitted changes.
- A full `cargo test --workspace` that has to rebuild can take the machine down when other projects are open (it restarted once).

## Notes from Wave 8 (2027-01-01)

- The Windows CI runner marks access entries differently from this machine (`icacls` shows an inherited entry without `(I)`, and a default entry with it): a test must check who has access, never the mark.
- `target\debug\incremental` grew to 29 GB and drive C: fell to 2.7 GB free with four workers building. Delete that folder when nobody builds; tell workers to keep no private build copies and to delete the `target` of old WSL clones.
- In WSL a full build with `-j 3` was stopped for low memory; `-j 1` went through.
- Idle workers can do read-only design notes while QA runs the full suites on a frozen tree (no cargo, no edits): the two Wave 9 notes in `.team/` came from that.
- A worker that checks "seen failing without the fix" by editing the shared checkout breaks the others' builds for minutes; have it say so, or use a stash-free private copy and delete it.
- `herdr agent prompt` from Git Bash: give the brief path with forward slashes; a `\$name` in double quotes is refused by the shell tool.
- The user keeps a test repository of their own in `..\relay-test` with a running `rlyd`: leave it and its processes alone.
