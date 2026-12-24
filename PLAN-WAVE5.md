# Relay (`rly`) — Wave 5 (Slice 4: Operator Surfaces) Lead Execution Plan

**Repository:** `C:\Users\obaid\Documents\Projects\relay`
**Spec:** `Relay-idea.md` Section 9, Slice 4: `rly tui` live dashboard (State DAG, Shadow Gate queue, per-agent token/effort gauges, one-key Handoff / Escalate / Promote, `rly attach`) and an optional static web page served by `rlyd`. Principle 6 holds: every surface is a thin client over `rlyd`'s typed HTTP/WS API.
**Baseline:** `a3175f0` (310 tests on Windows, 303 on Linux, 0 clippy warnings).
**Also in this wave:** the P1 items and four P2 items from `KNOWN-LIMITS.md` (1.1, 1.2, 1.3, 2.1, 2.3, 4.1, 4.2, 6.1, 6.4, 1.11).

---

## 1. Team (Herdr workspace `w5`, tab `w5:t3`)

One shared checkout, one owner per path, workers never commit. Rules: `.team/RULES.md`. Briefs: `.team/inbox/<name>.md`. Reports: `.team/outbox/<name>.md`.

| Pane | Agent | Model | Exclusive Wave 5 ownership |
| :--- | :--- | :--- | :--- |
| `w5:p1` | **Lead** | Fable 5.2 | all `Cargo.toml`, `Cargo.lock`, `crates/rly-core/**`, `.github/**`, `README.md`, `KNOWN-LIMITS.md`, `PLAN-WAVE5.md`, review, integration, commit |
| `w5:p8` | **`cli-tui`** | Opus 5.6 high | `crates/rly-cli/src/**`, `crates/rly-mcp/src/**`; in Stage 2 also `crates/rly-daemon/ui/**` |
| `w5:p7` | **`gate-semantic`** | Opus 5.6 xhigh | `crates/rly-daemon/src/**`; in Stage 1 also `crates/rly-daemon/ui/**` (placeholder page) |
| `w5:p6` | **`vcs-core`** | Sonnet 5.6 high | `crates/rly-gate/src/**`, `crates/rly-runtime/src/**` |
| `w5:p9` | **`qa-verifier`** | Sonnet 5.6 high | `crates/rly-cli/tests/**`, `scripts/**` |

---

## 2. Stage 0 — Lead contract lock (done before dispatch)

- **Formatting:** `cargo fmt --all` run once; `cargo fmt --all -- --check` is now part of "green".
- **Dependencies:** `ratatui = "0.30"` (locked at 0.30.2; use its re-exported `ratatui::crossterm`, do not add `crossterm` separately). `tokio-tungstenite` is now a normal dependency of `rly-cli` for the `/ws` event stream.
- **Operator API (`rly-core/src/api.rs`):**
  - `ROUTE_DASHBOARD` `GET /api/v1/dashboard` → `DashboardSnapshot { generated_at_ms, status, workspaces, nodes, nodes_total, gate_activity, self_heal, leases, promote_target_branch }`; JSON-RPC `RPC_DASHBOARD`.
  - `ROUTE_STATES` `GET /api/v1/states` (`StatesQuery { workspace, limit }`) → `StatesResponse { nodes, total }`, oldest first, newest `limit` kept (`DEFAULT_STATES_LIMIT` = 200, `0` = all); JSON-RPC `RPC_STATES_LIST`. `GET /api/v1/states/:id` → the full `StateNode`.
  - `ROUTE_WORKSPACES` `GET /api/v1/workspaces` → `Vec<WorkspaceRecord>`.
  - In the dashboard and the states list, every verification report is cut to its last `LIST_REPORT_TAIL_BYTES` (4096) of `stdout` and `stderr` with `StateNode::with_truncated_report`; this includes the nodes inside `status.gate`. The single-state route returns the full report.
  - `GateActivity { running, started_at_ms, state_ids }`.
  - New `DaemonEvent` variants: `StateNodeCreated { node }`, `WorkspaceUpdated { workspace }`, `GateRunStarted { state_ids, started_at_ms }`, `Promoted { result }`.
  - `ROUTE_UI` `GET /ui`: the static operator page, served without authentication and holding no secrets; the page asks for the token.
- **Compare-and-swap ref update:** `GitPlumbing::update_ref_if(ref_name, new_sha, expected_old: Option<&str>) -> Result<bool>` (`None` = must not exist; `Ok(false)` = lost the race, nothing changed). `GitCliPlumbing` uses `git update-ref <ref> <new> <old>`; the trait default is a non-atomic fallback for test doubles.
- **Git version:** `rly_core::ensure_supported_git()`, `installed_git_version()`, `check_git_version()`, `parse_git_version()`, `MIN_GIT_VERSION = (2, 38)`. Errors are `RlyError::Config` with both versions in the text.
- **Blueprint permission mode:** `TeamAgentSpec.permission_mode: Option<String>` (`accept-edits` | `auto` | `plan`, same values as `rly run --permission-mode`; omitted = the CLI default).
- **Re-verification marker:** `GateCandidateResult.reverify_target: Option<String>` — `Some(target branch)` when the result is a re-verification asked for by a refused promote rather than a queued checkpoint.
- **CI:** `.github/workflows/ci.yml` runs fmt, clippy and tests on Windows, Linux and macOS. It has never run: nothing is pushed.

---

## 3. Stage 1 — Parallel work

Task briefs hold the detail. Summary:

- **`cli-tui` (W5-TUI):** `rly tui` in `crates/rly-cli/src/tui/**`; `DaemonClient::{dashboard, states, state, workspaces}` in `rly-mcp`; `rly tui --snapshot` prints one rendered frame and exits (headless check); `permission_mode` on the MCP spawn tool and in the default blueprint that `rly init` writes; the Git version check in `rly init`.
- **`gate-semantic` (W5-DAEMON):** the four new routes, `GET /ui`, the new events and `GateActivity`; Git version check at daemon start; blueprint `permission_mode` applied in `team_up`; telemetry persisted across a restart (4.2); a self-heal loop survives a hard kill (4.1); re-verification results never blame a worker (2.3, daemon half).
- **`vcs-core` (W5-GATE):** promote uses `update_ref_if` (2.1); re-verification results carry `reverify_target` (2.3, gate half); a truthful message for 2.2; confine `agy` workers to their workspace (6.1, with 6.3).
- **`qa-verifier` (W5-QA):** route, event and restart tests through a real `rlyd`; promote race test; `scripts/smoke.sh` (1.4); the Linux run in WSL; TUI snapshot checks once `--snapshot` exists.

## 4. Stage 2 — Web page, review, verification

1. `cli-tui` writes the read-only operator page in `crates/rly-daemon/ui/` (one HTML file with inline CSS and JS, no build step, no external requests), on the same dashboard route and `/ws`. No control actions from the browser in this wave; `rlyd` stays bound to `127.0.0.1`.
2. `gate-semantic` reviews the merged result (read-only).
3. Lead: read each report, then the diff, and spot-check claims. `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --offline -- -D warnings` and `cargo test --workspace --offline` green on three consecutive runs on Windows, and in WSL on Linux.
4. Lead: `scripts\smoke.ps1`, the live two-agent script, and `rly tui` driven by hand against a live `rlyd`.
5. Lead: update `README.md` and `KNOWN-LIMITS.md`, report to the user. Commit only on the user's word.
