# Relay (`rly`) — Wave 6 (Trust Boundary and Live Proof) Lead Execution Plan

**Repository:** `C:\Users\obaid\Documents\Projects\relay`
**Baseline:** `2abd581` (462 tests on Windows, 0 clippy warnings).
**Goal:** agents stop holding the operator's credential (`KNOWN-LIMITS.md` 6.11), promote stops
taking agent changes to Relay's own configuration silently (2.17), the page stops putting the
token in an address (9.1), and the live runs that nobody has repeated are repeated (7.0, 7.3, 6.4).

Decisions by the user (2026-12-24): the repository is public at
`https://github.com/obaid22192/relay.git`; promote refuses configuration changes unless
`--allow-config-change` is given; the web page stays read-only; all workers stay on Claude Code
and `agy` quota is kept for the live runs; the operator token lives outside the repository and
the remaining gap for unconfined agents is documented, not hidden.

---

## 1. Team (herdr workspace `w5`, tab `w5:t3`)

One shared checkout, one owner per path, workers never commit. Rules: `.team/RULES.md`.

| Pane | Agent | Model | Exclusive Wave 6 ownership |
| :--- | :--- | :--- | :--- |
| `w5:p1` | **Lead** | Fable 5.2 | all `Cargo.toml`, `Cargo.lock`, `crates/rly-core/**`, `.github/**`, `README.md`, `KNOWN-LIMITS.md`, `PLAN-WAVE6.md`, review, live runs, commit |
| `w5:p7` | **`gate-semantic`** | Opus 5.6 xhigh | `crates/rly-daemon/src/**`; reviewer of the base and of the merged result |
| `w5:p8` | **`cli-tui`** | Opus 5.6 high | `crates/rly-cli/src/**`, `crates/rly-mcp/src/**`, `crates/rly-daemon/ui/**` |
| `w5:p6` | **`vcs-core`** | Sonnet 5.6 high | `crates/rly-gate/src/**`, `crates/rly-runtime/src/**` |
| `w5:p9` | **`qa-verifier`** | Sonnet 5.6 high | `crates/rly-cli/tests/**`, `scripts/**` |

---

## 2. Stage 0 — Lead contract (done before dispatch)

All of it is in `rly-core` and compiles with the rest of the workspace unchanged in behaviour.

### 2.1 Two tokens (`crates/rly-core/src/auth.rs`)

- `TokenScope { Agent, Operator }`, `TokenScope::allows(required)`.
- `rlyd` issues **two** tokens at start.
  - The **agent token** goes to `.relay/daemon.json` (`DaemonLockInfo.token`), as today.
  - The **operator token** goes to a second `DaemonLockInfo` file in `operator_dir()`, named
    `operator_lock_file_name(pid, started_at_ms)`. `.relay/daemon.json` points to it with the new
    field `DaemonLockInfo.operator_lock: Option<PathBuf>`; in the operator file that field is `None`.
  - `operator_dir()`: `$RLY_OPERATOR_DIR` (`ENV_OPERATOR_DIR`), else `%LOCALAPPDATA%\relay\operator`,
    else `$XDG_STATE_HOME/relay/operator`, else `$HOME/.local/state/relay/operator`.
- Which token opens what: `AGENT_ROUTES` (method and route template) and `AGENT_RPC_METHODS`.
  `required_scope(method, path)` and `rpc_required_scope(method)` answer for any route or method;
  **anything not listed needs the operator token**, unknown routes included.
  - Agent: `GET status`, `GET agents`, `GET agents/:id`, `POST agents/:id/handoff` (not forced),
    bus send and read, checkpoints, rewind, fork, `GET gate/status`, `GET gate/heal`, leases
    (list, touch, release), alerts, `hook/pre-edit`, `team/control`, and `POST /rpc` for the
    listed methods.
  - Operator only: shutdown, `GET teams`, `teams/up`, `agents/spawn`, agent stop / prompt / compute /
    telemetry, approvals (list and resolve), `gate/run`, promote, dashboard, states, workspaces,
    `/ws`, and a handoff with `force: true` (`handoff_required_scope`).
- Errors: unknown token `401` with code `API_CODE_UNAUTHORIZED`; agent token on an operator route
  `403` with code `API_CODE_OPERATOR_REQUIRED`; over JSON-RPC, error `RPC_ERROR_OPERATOR_REQUIRED`
  (`-32003`) with `data.code` set to the same string.
- New constants for route templates and RPC names that were string literals:
  `ROUTE_AGENT_BY_ID`, `ROUTE_AGENT_HANDOFF`, `RPC_BUS_SEND`, `RPC_BUS_MESSAGES`,
  `RPC_GATE_STATUS`, `RPC_AGENTS_LIST`, `RPC_AGENTS_HANDOFF`, `RPC_HOOK_PRE_EDIT`.

### 2.2 WebSocket without a token in the address (9.1)

`/ws` takes the **operator** token from the `Authorization` header (the TUI) or from the
`Sec-WebSocket-Protocol` request header (the page): the client offers `WS_PROTOCOL` (`rly.v1`)
and `WS_BEARER_PROTOCOL_PREFIX` + token (`ws_protocols_for`, `ws_bearer_from_protocols`), and the
daemon answers with `rly.v1`. `?token=` is no longer read.

### 2.3 Configuration changes in promote (2.17)

- `PromoteRequest.allow_config_change` and `PromoteApiRequest.allow_config_change` (default `false`).
- `is_relay_config_path(rel_path)`: `relay.toml`, or anything under `.relay/teams/`.
- `RlyError::PromoteConfigChange(paths)`: returned when the tree to promote differs from the
  target branch on such a path and the request did not allow it.

### 2.4 What this does not give (stays in `KNOWN-LIMITS.md`)

- Agents run as the operator's OS user. An agent with an unconfined shell (`claude`) can read the
  operator file, or simply run `rly promote` itself. Confined `agy` agents cannot.
- All agents share one agent token; the `agent_id` in a request is the caller's own claim.

---

## 3. Stage 1 — Parallel work (briefs hold the detail)

- **`gate-semantic` (W6-DAEMON):** first a short review of the Stage 0 contract. Then: issue and
  store both tokens, the operator file (owner-only, removed at shutdown, stale ones reaped),
  scope check on every route and RPC method, the forced-handoff rule, `/ws` as in 2.2,
  `PromoteConfigChange` as `409`, `DaemonHandle::operator_lock_info()`.
- **`cli-tui` (W6-CLIENT):** `rly-mcp` client can load either credential; every `rly` command
  uses the operator one, `rly mcp` and `rly hook` the agent one; a clear message on `403`; the TUI
  and `rly ui` use the operator token; the page authenticates `/ws` as in 2.2;
  `rly promote --allow-config-change`.
- **`vcs-core` (W6-GATE):** promote refuses configuration changes (2.3); the `agy` sandbox denies
  `operator_dir()`; a `claude` agent is denied reading it as far as its permission settings can.
- **`qa-verifier` (W6-QA):** a route-by-token matrix through a real `rlyd`; `/ws` cases; hooks and
  MCP working with the agent token alone; the promote refusal end to end; scripts updated for the
  split; then the Linux run.

## 4. Stage 2 — Review, live proof, docs

1. `gate-semantic` reviews the merged result (read-only). Blockers are fixed; the rest goes to
   `KNOWN-LIMITS.md`.
2. Lead: fmt, clippy, `cargo test --workspace --offline` three times on Windows; Linux in WSL;
   `scripts\smoke.ps1`.
3. Lead: `scripts\live-two-agent.ps1 -CheckoutCli agy` (7.0), a context-driven handoff with real
   CLIs and a small window (7.3), an `agy` to `claude` handoff in one workspace (6.4).
4. Lead: `README.md`, `KNOWN-LIMITS.md`, report to the user. Commit and push only on the user's word.

## 5. Not in this wave

Sandbox for agent-written code run by the gate (6.1), cross-process lock on the shadow workspace
(2.16), detached `/agents/spawn` and `/teams/up` (6.12), control actions in the web page.

## 6. Result (2026-12-24)

- Built as planned, plus what two cross-reviews and the live runs found: an agent token can no
  longer start a program of its choice (fork then handoff, binary override, `env`, extra
  arguments, PTY mode), speak as the operator on the bus, replace a running agent by a spawn, or
  prompt another agent through a checkpoint or fork; `rly ui --open` no longer writes the token
  into the temporary folder; a damaged `daemon.json` is an error, not "no daemon"; the client
  bypasses proxies and checks the repository of a lock; a context handoff that cannot help is
  not repeated.
- Checks on the final tree: Windows fmt and clippy clean, `cargo test --workspace --offline`
  550 passed, 0 failed, three times; `scripts\smoke.ps1` 16 of 16. Linux (WSL2): clippy clean,
  541 passed, 0 failed, `scripts/smoke.sh` 16 of 16.
- Live: `scripts\live-two-agent.ps1 -CheckoutCli agy` 21 of 21; a real `claude` worker refused
  the operator folder three ways; a context-driven handoff and an `agy` to `claude` switch ran.
- Left open: `KNOWN-LIMITS.md` 6.11 (what the token does not stop), 6.14 to 6.20, 5.x (handoff
  switch), 2.17 (what the promote check does not see).
- Committed and pushed on 2026-12-24 (`origin` is `https://github.com/obaid22192/relay.git`,
  public). The first CI runs failed on all three systems; four follow-up commits made run
  `51616933193` green on Windows, Linux and macOS. They fixed one real bug (on macOS, stopping an
  agent whose process group had already exited returned `EPERM`), turned `core.autocrlf` off in
  the Windows job, and steadied three tests that assumed the developer machine (file-watcher
  timing, the rights an administrator account adds to a new file).
