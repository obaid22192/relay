# Relay — Wave 7 plan: close the P1 limits

Approved by the user on 2026-12-24. There is no slice left in `Relay-idea.md`; this wave works
through `KNOWN-LIMITS.md`.

## 1. Decisions

1. **Agent-started workers in autonomous mode** need the operator's approval when the new process
   would be less confined than the agent that asks (`Confinement` in `rly-core`,
   `rly_runtime::confinement_of`). Like-for-like spawns stay unattended.
2. **Gate sandbox (6.1):** a time-boxed spike on Windows first (Stage B). Build it only if
   `cargo test` runs inside a restricted process that cannot read the operator folder or write
   outside the shadow workspace. Otherwise 6.1 stays a limit, with the findings written down.
3. **Licence:** open; the user picks.
4. **Models:** all four workers stay on Claude Code. `agy` quota is kept for the live runs.

## 2. Base (lead, in `rly-core`, snapshot `84a5389` on `integration`)

- **6.14** `GitCliPlumbing::checkpoint_tree` leaves junctions out of a snapshot; rewind and
  materialize remove a junction that is not ignored (the link only) before Git touches the tree,
  so nothing is written or deleted through one. Ignored junctions (linked dependencies) are left
  alone. Windows only; elsewhere Git does not follow links.
- **6.15 / 6.11** contract in `auth.rs`: `Caller`, `AgentToken`, `ENV_AGENT_TOKEN`,
  `SHARED_ROUTES`, `SHARED_RPC_METHODS`, `needs_own_token`, `rpc_needs_own_token`, the codes
  `agent_token_required` and `other_agent`. `SpawnConfig` gains `agent_token` and `operator_dir`.
- **6.20** `ApiComputeRequest.permission_mode`.
- **6.17** workspace names are compared without case (`insert_workspace`, `get_workspace`).
- `Confinement` (core) and `rly_runtime::confinement_of`.

## 3. Owners (one owner per path; workers never commit)

| Owner | Paths | Task |
|---|---|---|
| lead | every `Cargo.toml`, `Cargo.lock`, `crates/rly-core/**`, `.github/**`, the docs | base, review, full runs |
| `gate-semantic` | `crates/rly-daemon/**` | W7-DAEMON: tokens per agent and the checks on them, the approval of decision 1, compute permission mode, detach spawn and team up; reviews the base and the merged result |
| `cli-tui` | `crates/rly-cli/src/**`, `crates/rly-mcp/**` | W7-CLI: the client uses the agent's own token, `rly compute --permission-mode` |
| `vcs-core` | `crates/rly-runtime/**`, `crates/rly-gate/**` | W7-RUNTIME: hand the token and the operator folder to the adapters, 6.16, 2.16, the sandbox spike |
| `qa-verifier` | `crates/rly-cli/tests/**`, `scripts/**` | W7-QA: `core.autocrlf=true` run (1.3), tests through the daemon for all of the above |

## 4. Stage B

Decided after the spike report (`.team/outbox/vcs-core.md`).

## 5. Result (2026-12-25)

Snapshot `e1dec71` on `integration`; nothing committed to `main`.

**Done, each with tests**
- 6.14: checkpoints leave junctions out; rewind and materialize remove a junction in the way, also a dangling one; Relay's Git in a work tree runs no hook (absolute no-hooks path), no `fsmonitor`, no filter of a nested repository, and never recurses into submodules.
- 6.11 / 6.15: a token per agent (`RLY_AGENT_TOKEN`); the token in `.relay/daemon.json` only reads; a confined agent asking for a less confined one waits for the operator, also in autonomous mode.
- 6.1: the gate's verification command runs at low integrity on Windows (`[verification] sandbox`, default `auto`).
- 6.20: `rly compute --permission-mode`; a blueprint's mode survives a CLI switch.
- 1.3 (partly), 2.16, 6.12, 6.16, 6.17; a gate run that ends in an error is logged, shown and retried.

**Checks on the final tree**
- Windows: `cargo test --workspace` 644 passed, 0 failed, 5 ignored: three runs in a row (`qa-verifier`) and one more by the lead after the last fix. Clippy `-D warnings` and fmt clean. `scripts\smoke.ps1` 16 of 16, three times. 15 changed test targets 10 of 10 or more.
- Linux (WSL): Clippy clean; 605 passed, 0 failed, 6 ignored, one run; `scripts/smoke.sh` 16 of 16 three times; `scripts/tui-signals.sh` passed (both before the last one-line test fix).
- Live: `scripts\live-two-agent.ps1 -CheckoutCli agy`, real `claude` (haiku) and `agy`: 21 passed, 0 failed, sandbox on.
- `core.autocrlf=true`: 626 passed, 18 failed, all tests that compare bytes and expect LF.

**Not checked**
- macOS: nothing ran. CI on any system: nothing is pushed.
- One unexplained failure in `wave6_token_scopes` (two tests, "error sending request", once in about 45 runs, log lost).
- The web page's gate error line was not opened in a browser. The 5-minute gate retry is scheduled in a test, not seen firing.
- The sandbox on real projects beyond the small Rust fixture; see `KNOWN-LIMITS.md` 6.21.

**Review** (`gate-semantic`, twice): base review 2 blockers, final review 2 blockers and 7 should-fix; all fixed. What is left is in `KNOWN-LIMITS.md` 6.11, 6.14, 6.15, 6.21 to 6.23.

**Open with the user:** licence; sandbox default (now on for Windows); bus pins (6.11 c); commit to `main` and CI.
