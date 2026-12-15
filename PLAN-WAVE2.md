# Relay (`rly`) — Wave 2 (Slice 2) Lead Execution Plan

**Repository:** `C:\Users\obaid\Documents\Projects\relay`
**Authoritative Spec:** `C:\Users\obaid\Documents\Projects\relay\Relay-idea.md` (Sections 4, 5, 6, 7, 8, and Slice 2 in Section 9)
**Baseline Commit:** `efbef4d` (Slice 1 complete: `rly-core`, `rly-gate`, `rly-cli`, 64 tests passing, 0 clippy warnings)

---

## 1. Live Team Topology (Herdr Workspace `w5` — `relay`)

Lead runs in **`w5:p1`** (tab `w5:t1`). All 4 implementation/verification agents are live, cleared, and `interactive_ready` in tab **`w5:t2`** (`teams`):

| Pane | Agent Name | Model | Exclusive Slice 2 Ownership |
| :--- | :--- | :--- | :--- |
| `w5:p1` | **Lead** | *(Current session)* | `PLAN-WAVE2.md`, root `Cargo.toml`, `Cargo.lock`, `.relay/teams/*.toml`, `crates/rly-core/**` (Stage 0 contract lock), reviews, integration, final verification & commit |
| `w5:p2` | **`vcs-core`** | Gemini 4 Neon High | `crates/rly-runtime/**` |
| `w5:p3` | **`gate-semantic`** | Gemini 4 Neon High | `crates/rly-daemon/**` |
| `w5:p4` | **`cli-tui`** | Gemini 4 Neon High | `crates/rly-mcp/**` and `crates/rly-cli/src/**` |
| `w5:p5` | **`qa-verifier`** | Gemini 4 Hydrogen High | `crates/rly-cli/tests/**` (Slice 2 integration & Windows E2E tests) |

### Non-Negotiable Constraints
1. **Exclusive Herdr Coordination:** Coordinate only with the 4 live Herdr agents in `w5:t2` via `herdr agent prompt`/`wait`/`read`. No extra panes, no `/teamwork` subagents.
2. **Never touch workspace `w1` (`myelin`)** or close panes/tabs we did not create.
3. **No Opus or Claude Sonnet models on `agy`:** Use Gemini 4 Neon / Hydrogen only. Quote `'--'` in Windows PowerShell 5.1 if restarting any agent.
4. **Zero File-Overlap Rule:** Workers edit ONLY their assigned crate/paths. Never edit root `Cargo.toml`, `Cargo.lock`, or `crates/rly-core/**` during Stage 1 (request changes from Lead if needed).
5. **Windows-First, Cross-Platform from Day 1:** Windows Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) + Unix process groups (`setpgid`/`killpg`), ConPTY/POSIX PTY via `portable-pty`, localhost HTTP/JSON-RPC + WebSocket IPC (`127.0.0.1:<port>`) with `.relay/daemon.json` bearer token and stale-lock hygiene.

---

## 2. Stage 0 — Lead Contract Lock (Lead Only, Before Dispatching)

Execute completely in `w5:p1` before prompting workers:

1. **Workspace Expansion (`Cargo.toml`):**
   - Add members: `crates/rly-runtime`, `crates/rly-daemon`, `crates/rly-mcp`.
   - Pin workspace dependencies: `tokio` (`full`), `async-trait`, `axum` (`ws`, `json`), `reqwest` (`default-features = false`, `json`), `tokio-tungstenite`, `futures-util`, `portable-pty`, `rand`, `tracing`, `tracing-subscriber` (`env-filter`), and expand `windows-sys` features with `Win32_System_JobObjects`, `Win32_System_Threading`, `Win32_Security`.
2. **Lock Shared Slice 2 Contracts in `rly-core`:**
   - `crates/rly-core/src/runtime.rs`:
     - `AdapterMode` (`StructuredStream`, `InteractivePty`)
     - `AgentStatus` (`Starting`, `Running`, `Idle`, `HandingOff`, `Stopped`, `Failed`)
     - `TokenUsage` (`input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `context_window`, `cost_usd`)
     - `StreamEvent` (`SessionInit`, `AssistantText`, `ToolUse`, `ToolResult`, `Usage`, `TurnComplete`, `Error`, `Exited`)
     - `SpawnConfig` (agent_id, workspace_id, workspace_path, role, compute, prompt, append_system_prompt, mcp_config_path, settings_path, json_schema, resume_session_id, env, cli_binary_override, extra_args, mode)
     - `HandoffTrigger` (`ContextThreshold`, `ConsecutiveGateFailures`, `AgentRequested`, `UserRequested`, `ComputeEscalation`)
     - `HandoffRequest`, `HandoffOutcome`, `ComputeSwitchRequest`, `ComputeEvent`, `RuntimeAgentInfo`
     - `AgentAdapter` trait (`cli_name`, `mode`, `build_command_args`, `parse_stream_line`, `format_user_turn`)
     - `handoff_brief_json_schema()` & deterministic `estimate_tokens()` + `MAX_HANDOFF_BRIEF_TOKENS = 4000`.
   - `crates/rly-core/src/api.rs`:
     - `DaemonLockInfo` (`.relay/daemon.json`: `pid`, `host`, `port`, `token`, `repo_root`, `started_at_ms`, `version`)
     - `AgentTelemetry` (`agent_id`, `workspace_id`, `compute`, `status`, `session_id`, `pid`, `usage`, `utilization`, `consecutive_gate_failures`, `handoff_count`, `warn_triggered`, `compact_triggered`)
     - `PendingApproval` (`id`, `kind`, `agent_id`, `reason`, `requested_compute`, `created_at_ms`, `resolved`, `approved`)
     - `DaemonEvent` (WebSocket broadcast enum: `AgentStream`, `BusMessage`, `TelemetryUpdate`, `HandoffCompleted`, `ApprovalRequired`, `GateUpdate`, `DaemonShuttingDown`)
     - Typed REST + JSON-RPC 2.0 request/response DTOs (`JsonRpcRequest`, `JsonRpcResponse`, `HealthResponse`, `DaemonStatusResponse`, `TeamUpRequest`, `TeamUpResponse`, `SpawnAgentRequest`, `PromptAgentRequest`, `ApiHandoffRequest`, `ApiComputeRequest`, `TelemetryIngestRequest`, `ResolveApprovalRequest`, `BusSendRequest`, `BusMessagesQuery`, `CheckpointApiRequest`, `RewindApiRequest`, `ForkApiRequest`, `HookPreEditRequest`, `HookPreEditResponse`, `TeamControlRequest`, `TeamControlResponse`) and canonical route constants (`ROUTE_HEALTH`, `ROUTE_RPC`, `ROUTE_WS`, `/api/v1/*`).
   - `crates/rly-core/src/error.rs`: Add `Runtime`, `Daemon`, `Auth`, `Mcp`, `AgentNotFound`, `ApprovalRequired`, `Handoff` error variants.
   - `crates/rly-core/src/traits.rs` & `store.rs` & `config.rs`:
     - Add `compute_events` table to SQLite schema (`schema_version = "2"` idempotent migration).
     - Add `StateStore` methods: `get_handoff_brief`, `list_handoff_briefs`, `list_messages_since`, `list_pinned_decisions`, `insert_compute_event`, `list_compute_events`, `update_workspace_compute`.
     - Add `config::daemon_lock_path`, `config::teams_dir`, `config::save_team_blueprint`.
3. **Compiling Crate Stubs:**
   - `crates/rly-runtime/` (`Cargo.toml`, `src/lib.rs`, `src/process/mod.rs`, `src/adapters/mod.rs`, `src/handoff.rs`, `src/manager.rs`)
   - `crates/rly-daemon/` (`Cargo.toml`, `src/lib.rs`, `src/main.rs` binary `rlyd`)
   - `crates/rly-mcp/` (`Cargo.toml`, `src/lib.rs`, `src/client.rs`, `src/mcp.rs`, `src/hook.rs`)
   - Update `crates/rly-cli/Cargo.toml` to depend on `rly-runtime`, `rly-daemon`, `rly-mcp`, `tokio`, `reqwest`, `futures-util`, `tokio-tungstenite`.
   - Add sample `.relay/teams/feature-squad.toml` (cross-vendor `claude` + `agy` blueprint matching spec Section 4.2).
4. **Baseline Gate:**
   - Run `cargo fetch` (once), `cargo check --workspace --offline`, `cargo test -p rly-core --offline`, then commit `"feat: lock Slice 2 workspace and runtime/daemon/mcp contracts"`.

---

## 3. Stage 1 — Parallel Build Wave (4 Live Herdr Agents in `w5:t2`)

### 3.1 `vcs-core` (`w5:p2`) — `crates/rly-runtime/**`
Deliverables:
1. **Cross-Platform Process Tree Hygiene (`src/process/`):**
   - `windows.rs` (`#[cfg(windows)]`): Windows Job Object (`CreateJobObjectW` + `SetInformationJobObject` with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `AssignProcessToJobObject` + `TerminateJobObject` + `CloseHandle`) wrapping spawned child processes so terminating or dropping the handle cleanly reaps the child AND all descendant processes. Also include `is_pid_alive(pid: u32) -> bool`.
   - `unix.rs` (`#[cfg(unix)]`): `setpgid(0, 0)` on spawn + `killpg` termination + `is_pid_alive`.
   - `ManagedProcess` wrapper with async NDJSON stdin/stdout/stderr channels, PID tracking, and clean `terminate()` / `Drop` cleanup.
2. **Dual-Mode CLI Adapters (`src/adapters/`):**
   - `claude.rs` (`ClaudeAdapter`): Builds `claude -p --input-format stream-json --output-format stream-json` with `--model`, `--effort`, ephemeral `--mcp-config`, ephemeral `--settings`, `--append-system-prompt`, `--resume <session_id>`. Parses Claude stream-json NDJSON (`system/init`, `assistant`, `tool_use`, `tool_result`, `result` with token usage & cost, `error`) into `StreamEvent`.
   - `agy.rs` (`AntigravityAdapter`): Builds `agy -p --input-format stream-json --output-format stream-json` with `--model`, `--effort`, `--mode`, ephemeral `--settings`, `--json-schema`, `--resume <conversation_id>`. Parses Antigravity stream-json / ACP-style NDJSON envelopes into `StreamEvent`.
   - `pty.rs` (`GenericPtyAdapter`): Uses `portable-pty` (`native_pty_system()`) for interactive ConPTY (Windows) / POSIX PTY (Unix) spawning, streaming output, writing input, resizing, and clean teardown.
   - `adapter_for_cli(cli: &str)` registry returning the matching adapter (`claude` → `ClaudeAdapter`, `agy` → `AntigravityAdapter`, others → `GenericPtyAdapter`).
   - Ephemeral config materializer: writes temporary per-agent `--mcp-config` and `--settings` files under `.relay/runtime/<agent_id>/` without ever mutating global user config.
3. **Deterministic `Checkpoint → HandoffBrief → Respawn` Engine (`src/handoff.rs` & `src/manager.rs`):**
   - `RuntimeManager`: manages active `ManagedAgent`s (process handles, session IDs, compute profiles, stream event broadcast).
   - `HandoffCoordinator`: executes atomic `Checkpoint → HandoffBrief → Respawn`:
     1. Anchors workspace to immutable `StateNode` (`S_k`) via `GitPlumbing::checkpoint_tree` + `StateStore::insert_state_node` + `update_workspace_head`.
     2. Loads pinned `#team-decisions` from `StateStore::list_pinned_decisions()` and verified `StateNode` progress.
     3. Compiles bounded `HandoffBrief` (`<= 4,000` tokens, schema-validated, preserving `pinned_objective`, `pinned_decisions`, `verified_progress`, `ruled_out_paths`, `next_actions`), stores it in SQLite, posts to `#handoffs` channel, and records a `ComputeEvent`.
     4. Cleanly terminates old agent process (reaping Windows Job Object / Unix process group).
     5. Respawns target CLI/model/effort in the **same workspace at `S_k`**, injecting the compiled `HandoffBrief` + `#team-decisions` via `--append-system-prompt` / initial system context, and updates `workspace.compute` in SQLite.
   - Unit tests covering Claude/Antigravity NDJSON parsing, ephemeral settings generation, HandoffBrief token budget & `#team-decisions` preservation, and real Windows Job Object descendant process-tree termination.

### 3.2 `gate-semantic` (`w5:p3`) — `crates/rly-daemon/**`
Deliverables:
1. **Daemon Lock & Stale-Lock Hygiene (`src/lock.rs`):**
   - Generate cryptographically random 32-byte hex bearer token (`rand`).
   - Write `.relay/daemon.json` (`DaemonLockInfo`) atomically with user-only permissions (`0600` on Unix; restricted ACL / safe write on Windows).
   - `inspect_daemon_lock` & `reap_stale_lock`: checks PID liveness (`rly_runtime::is_pid_alive`) and optional `/health` probe; cleanly removes stale locks from crashed daemons.
2. **Auth Middleware & Localhost HTTP/JSON-RPC + WS Server (`src/auth.rs`, `src/server.rs`, `src/routes.rs`):**
   - `axum` server bound strictly to `127.0.0.1:<port>` (default `7501`, or `0` for ephemeral port in tests).
   - Constant-time bearer token validation on all `/api/v1/*`, `/rpc`, and `/ws` endpoints (rejecting missing/invalid token with `401 Unauthorized`).
   - Full REST `/api/v1/*` routes + JSON-RPC 2.0 `POST /rpc` dispatcher + WebSocket `GET /ws` broadcasting `DaemonEvent`s.
3. **`rly-bus` + `#team-decisions` (`src/bus.rs`):**
   - Persists messages in `.relay/relay.db` via `StateStore::insert_message` (`#team-decisions`, `#ast-alerts`, `#gate-events`, `#handoffs`, `dm:<agent>`).
   - Automatically pins `#team-decisions` messages (`pinned = true`) and broadcasts `DaemonEvent::BusMessage` to WebSocket subscribers.
   - `POST /api/v1/hook/pre-edit`: queries active `#ast-alerts` (leases/alerts) and `#team-decisions` and returns formatted context block for daemon-push CLI hooks.
4. **Live Telemetry, Context Thresholds & Governance (`src/telemetry.rs`, `src/state.rs`):**
   - Consumes live `StreamEvent::Usage` / `Error` / `TurnComplete` from `RuntimeManager` (and `POST /api/v1/agents/{id}/telemetry`) to track tokens, cost, utilization (`tokens / context_window`), and consecutive gate failures.
   - Evaluates per-agent `ContextPolicy` (`warn_at`, `compact_at`, `strategy`) and team `GovernanceMode`:
     - `autonomous` + `auto_handoff_respawn`: automatically triggers `Checkpoint → HandoffBrief → Respawn`.
     - `supervised` or `supervised_handoff`: pauses and creates a `PendingApproval`, broadcasts `DaemonEvent::ApprovalRequired`, and executes handoff/escalation once approved via `POST /api/v1/approvals/{id}/resolve`.
5. **Daemon Binary & Library (`src/lib.rs`, `src/main.rs`):**
   - `start_daemon(DaemonConfig) -> Result<DaemonHandle>` (clean startup + graceful shutdown reaping all managed agents and removing `.relay/daemon.json`).
   - `rlyd` binary accepting `--repo`, `--port`, `--team`, `--foreground`.
   - Comprehensive unit/integration tests inside `rly-daemon` for auth, stale-lock cleanup, bus/WS streaming, telemetry thresholds, and autonomous vs supervised handoff triggers.

### 3.3 `cli-tui` (`w5:p4`) — `crates/rly-mcp/**` & `crates/rly-cli/src/**`
Deliverables:
1. **Reusable Daemon HTTP Client (`crates/rly-mcp/src/client.rs`):**
   - Reads `.relay/daemon.json`, attaches `Authorization: Bearer <token>`, calls all `rly-core::api` endpoints cleanly with structured error mapping.
2. **Minimal 6-Tool MCP Stdio Bridge (`crates/rly-mcp/src/mcp.rs`):**
   - Implements JSON-RPC 2.0 MCP server over stdin/stdout (`initialize`, `notifications/initialized`, `tools/list`, `tools/call`, `ping`).
   - Exposes the exact 6 tools from `Relay-idea.md` Section 8.2:
     1. `rly_checkpoint` (`summary`, `ready_for_gate?`)
     2. `rly_rewind` / `rly_fork` (provide `rly_rewind` & `rly_fork`, or combined tool — let's expose the 6 canonical tools: `rly_checkpoint`, `rly_workspace_nav` or `rly_rewind`+`rly_fork`? Let's expose exact tool names: `rly_checkpoint`, `rly_rewind`, `rly_fork`, `rly_bus_post`, `rly_bus_read`, `rly_handoff`, `rly_team_control` — 7 clean tool entries matching Section 8.2's 6 numbered items where #2 lists `rly_rewind` / `rly_fork`!)
     - Every tool forwards directly to `rlyd` via `DaemonHttpClient` (thin client!).
     - Enforces `Lead-only` check on `rly_team_control`.
3. **Ephemeral `rly hook` Shim (`crates/rly-mcp/src/hook.rs`):**
   - `rly hook pre-edit [--file <path>] [--agent <id>]` (also parses Claude/Antigravity hook JSON on stdin if piped): calls `rlyd`'s `/api/v1/hook/pre-edit` and outputs active `#ast-alerts` & `#team-decisions` cleanly (no-ops gracefully if no daemon is running so user sessions are never broken).
4. **Slice 2 CLI Commands (`crates/rly-cli/src/{cli.rs, commands.rs, format.rs}`):**
   - Keep all Slice 1 commands 100% intact and passing!
   - Add Slice 2 commands matching `Relay-idea.md` Section 8.3:
     - `rly up --team <name> [--port <port>] [--foreground]` (loads blueprint, starts `rlyd` / boots team)
     - `rly daemon status|stop|serve [--port <port>]`
     - `rly team list | create <name> [--mode autonomous|supervised] [--description ...] | export <name> [--output <path>]`
     - `rly run --cli <cli> [--model <model>] [--effort <level>] [--role <role>] [--name <agent>] <prompt>`
     - `rly attach <agent_id>` (resumes session / attaches via `GenericPtyAdapter` or native `--resume`)
     - `rly handoff <agent_id> [--summary ...] [--ruled-out ...] [--next ...]`
     - `rly compute <agent_id> --cli <cli> --model <model> [--effort <level>]`
     - `rly bus send <channel> <message> [--from <agent>] [--pin]`
     - `rly bus read [--channel <channel>] [--since <id>]`
     - `rly mcp serve [--agent <id>] [--workspace <id>] [--role <role>]` (starts stdio MCP server)
     - `rly hook pre-edit [--file <path>] [--agent <id>]`
   - Support `--json` cleanly on all inspection/mutation commands.

### 3.4 `qa-verifier` (`w5:p5`) — `crates/rly-cli/tests/**`
Deliverables (new Slice 2 test suites alongside existing Slice 1 tests):
1. `slice2_daemon_ipc.rs`:
   - Starts real `rlyd` on ephemeral localhost port; verifies `.relay/daemon.json` creation & bearer token enforcement (`401` on missing/wrong token, `200` on valid token).
   - Verifies stale `.relay/daemon.json` lock detection & automatic reaping when PID is dead.
   - Verifies JSON-RPC `POST /rpc`, REST `/api/v1/*`, and live WebSocket `GET /ws` delivery of `#team-decisions` and bus events.
2. `slice2_adapters_and_jobs.rs`:
   - Tests `ClaudeAdapter` & `AntigravityAdapter` CLI arg construction (ephemeral `--settings`/`--mcp-config`, `--append-system-prompt`, `--json-schema`, `--resume`) and NDJSON `stream-json` parsing (usage, cache hits, cost, tool calls, session ID, turn completion).
   - **Windows Job Object Process-Tree Cleanup Test (real OS test on Windows):** spawns a parent process that launches a long-lived child process inside Relay's `ProcessTreeGuard` / Job Object, terminates the guard, and asserts BOTH parent and grandchild PIDs are dead within timeout!
   - Tests `GenericPtyAdapter` basic command execution & output capture on Windows ConPTY.
3. `slice2_mcp_and_hooks.rs`:
   - Drives `rly mcp serve` over real stdio pipes against a live `rlyd`, verifying `initialize`, `tools/list`, `rly_bus_post` (pinning `#team-decisions`), `rly_bus_read`, `rly_checkpoint`, and `rly_team_control` lead-only enforcement.
   - Verifies `rly hook pre-edit` returns pinned `#team-decisions` & active `#ast-alerts`.
4. `slice2_e2e_handoff.rs` (**Slice 2 Exit Criteria E2E Test**):
   - Boots a `claude` + `agy` cross-vendor squad via `rlyd` using a Team Blueprint and deterministic mock-stream-json adapter scripts (so tests run fast, offline, and reproducibly on Windows without paid API calls).
   - Pins an architectural invariant to `#team-decisions` (`rly bus send "#team-decisions" "..."`).
   - Has the `claude` worker make real file edits in its isolated workspace.
   - Triggers a **context handoff** (via context-threshold telemetry in `autonomous` mode AND verifies `supervised` approval gating).
   - Triggers a **cross-vendor escalation** (`claude` → `agy`, higher model/effort) via `Checkpoint → HandoffBrief → Respawn`.
   - Asserts:
     - Zero lost edits in the workspace (anchored `StateNode` preserves exact file tree).
     - Compiled `HandoffBrief` is `< 4,000` tokens, stored in SQLite, logged in `#handoffs`, and explicitly includes `#team-decisions`, `ruled_out_paths`, and `next_actions`.
     - Respawned `agy` process receives the `HandoffBrief` + `#team-decisions` in its fresh context.
     - On shutdown, every spawned child/descendant process is cleanly reaped and `.relay/daemon.json` is removed.

---

## 4. Stage 2 & Stage 3 — Integration, Verification & Sign-Off

1. Monitor all 4 agents via `herdr agent list` / `herdr agent wait` / `herdr agent read`.
2. Review diffs across all crates; run:
   - `cargo clippy --workspace --all-targets --offline -- -D warnings`
   - `cargo test --workspace --offline`
   - `cargo build --workspace --offline`
3. Drive targeted fix loops until 100% green (all Slice 1 + Slice 2 tests passing, 0 warnings).
4. Run a live Windows smoke test with built `target\debug\rly.exe` and `target\debug\rlyd.exe` (`rly init`, `rly team list/create/export`, live `rlyd`, `rly bus send/read`, `rly handoff`, `rly compute`, `rly hook pre-edit`, clean shutdown).
5. Commit the verified Slice 2 milestone and report results to the user.
