# Relay (`rly`) — Wave 3 (Slice 3) Lead Execution Plan

**Repository:** `C:\Users\obaid\Documents\Projects\relay`
**Authoritative Spec:** `Relay-idea.md` (Sections 3.1, 3.2, 6, 8, and Slice 3 in Section 9)
**Baseline Commit:** `d0c4361` (Slice 2 complete: 115 tests passing, 0 clippy warnings)
**Slice 3 Goal:** Daemon-Push Soft Leases & Closed-Loop Self-Healing.
**Exit Criteria:** Two parallel agents modifying coupled symbols receive automatic soft-lease warnings; a Gate breakage automatically routes compiler diagnostics back to the offending worker until the Shadow Queue turns green.

---

## 1. Live Team Topology (Herdr Workspace `w5`, tab `w5:t3` `teams`, 2x2)

Lead runs in `w5:p1`. Never touch workspace `w1` (`myelin`).

| Pane | Agent | Vendor | Model | Effort | Exclusive Slice 3 Ownership |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `w5:p1` | **Lead** | `claude` | Fable 5.2 | — | `PLAN-WAVE3.md`, root `Cargo.toml`, `Cargo.lock`, `crates/*/Cargo.toml`, `crates/rly-core/**`, review, integration, commit |
| `w5:p6` | **`vcs-core`** | `agy` | `gemini-4-neon-xhigh` | `xhigh` | `crates/rly-gate/src/**` |
| `w5:p7` | **`gate-semantic`** | `claude` | `claude-opus-5-6` | `xhigh` | `crates/rly-daemon/src/**` |
| `w5:p8` | **`cli-tui`** | `claude` | `claude-opus-5-6` | `high` | `crates/rly-runtime/src/adapters/ephemeral.rs`, `crates/rly-mcp/src/**`, `crates/rly-cli/src/**` |
| `w5:p9` | **`qa-verifier`** | `agy` | `gemini-4-neon-high` | `high` | `crates/rly-cli/tests/**` |

Why this mix: the daemon work (watcher + async gate automation + self-heal loop over `RuntimeManager`) is the hardest concurrency/integration piece → Claude Opus 5.6 at `xhigh`. The hook wiring depends on exact Claude Code `--settings` hook semantics → Claude Opus 5.6. The Tree-sitter indexer is a large, well-specified, parallelizable Rust build → Gemini Neon `xhigh`. The E2E suite is high-volume test authoring → Gemini Neon `high`. Two vendors, two agents each, so no single quota carries the wave.

### Non-Negotiable Constraints
1. **Zero file overlap.** Edit only the paths you own. Never edit root `Cargo.toml`, `Cargo.lock`, any `crates/*/Cargo.toml`, or `crates/rly-core/**`. Need a dependency or contract change? Stop and ask the Lead in your final report (state the exact change).
2. **Contracts are locked** in `crates/rly-core/src/semantic.rs`, `api.rs` (Slice 3 routes/DTOs), `types.rs` (`SemanticConfig`, `GateAutomationConfig`, `SemanticLease.symbol_kind`), `traits.rs` (`StateStore` lease/alert methods, `GitPlumbing::read_tree_file`), and the public signatures in `crates/rly-gate/src/{indexer,lease}.rs`. Do not change public signatures.
3. **All 120 existing tests stay green; 0 clippy warnings** (`cargo clippy --workspace --all-targets --offline -- -D warnings`).
4. **Shared `target/` dir:** four agents build concurrently. Use `--offline`, scope to your crate (`cargo check -p <crate>`, `cargo test -p <crate>`), expect `Blocking waiting for file lock` pauses. If another agent's crate is mid-edit and breaks your build, wait and retry — never fix files you don't own.
5. **Windows-first, cross-platform:** forward-slash workspace-relative paths in all lease data; tolerate CRLF vs LF; no Unix-only APIs without `cfg`. Any test/smoke that launches `rlyd.exe` must stop it in the same command/test.
6. **No git commits, no stash, no branch switching.** The Lead commits.
7. **Report format when done:** files changed, public API added, test counts (`cargo test -p <crate>` result line), clippy result for your crate, open issues / contract requests.

---

## 2. Stage 0 — Lead Contract Lock (DONE before dispatch)

- Workspace deps: `tree-sitter 0.25`, `tree-sitter-rust 0.24`, `tree-sitter-typescript 0.23`, `tree-sitter-javascript 0.25`, `tree-sitter-python 0.25`, `tree-sitter-go 0.25` (→ `rly-gate`), `notify 8` (→ `rly-daemon`). MSVC build verified.
- `rly-core/src/semantic.rs`: `SourceLanguage`, `SymbolKind`, `SymbolDef`, `ImportEdge`, `FileIndex`, `WorkspaceIndex::importers_of`, `SymbolIndexer` trait, `LeaseCollisionKind`, `LeaseCollision`, `SemanticAlert`, `format_semantic_alert`, `GateDiagnostic::from_report`, `SelfHealPhase`, `SelfHealStatus`, `format_self_heal_prompt`, `normalize_rel_path`, `rel_path_under`, constants `FILE_LEASE_SYMBOL`, `SOFT_LEASE_AGENT`, `SEMANTIC_ALERT_PREFIX`, `SELF_HEAL_PROMPT_PREFIX`.
- `rly-core/src/api.rs`: routes `ROUTE_LEASES`, `ROUTE_LEASES_TOUCH`, `ROUTE_LEASES_RELEASE`, `ROUTE_ALERTS`, `ROUTE_GATE_HEAL`; RPC names `RPC_LEASES_LIST|TOUCH|RELEASE`, `RPC_ALERTS_LIST`, `RPC_GATE_HEAL`; DTOs `LeasesQuery`, `LeasesResponse`, `LeaseTouchRequest/Response`, `LeaseReleaseRequest/Response`, `AlertsQuery`, `SelfHealResponse`; `HookPreEditRequest { workspace, symbols }`, `HookPreEditResponse { collisions }`; `DaemonEvent::{LeaseUpdated, SemanticAlert, SelfHeal}`.
- `rly-core/src/types.rs`: `RelayConfig.semantic: SemanticConfig { enabled, watch_debounce_ms, block_on_collision }`, `RelayConfig.gate: GateAutomationConfig { auto_run, self_heal, max_self_heal_attempts }`, `SemanticLease.symbol_kind`.
- `rly-core` store: SQLite schema v3 (`semantic_leases.symbol_kind`, `semantic_alerts` table), `StateStore::{replace_semantic_leases, delete_semantic_leases, insert_semantic_alert, list_semantic_alerts}`, `GitPlumbing::read_tree_file`.
- Stubs with locked signatures: `rly_gate::TreeSitterIndexer`, `rly_gate::SoftLeaseEngine`.
- Gate: clippy 0 warnings, 120 tests green → commit `feat: lock Slice 3 workspace and soft-lease/self-heal contracts`.

---

## 3. Stage 1 — Parallel Build Wave

### 3.1 `vcs-core` — `crates/rly-gate/src/**`
Implement the stubs in `indexer.rs` and `lease.rs` (keep every public signature; add private helpers/modules freely, e.g. `indexer/{rust,typescript,python,go}.rs`).

1. **`TreeSitterIndexer` (`impl rly_core::SymbolIndexer`)**
   - Grammars: `tree_sitter_rust::LANGUAGE`, `tree_sitter_typescript::{LANGUAGE_TYPESCRIPT, LANGUAGE_TSX}`, `tree_sitter_javascript::LANGUAGE`, `tree_sitter_python::LANGUAGE`, `tree_sitter_go::LANGUAGE` (`.into()` → `tree_sitter::Language`). Check the vendored crate sources under `~/.cargo/registry/src` for exact API (tree-sitter 0.25: `QueryCursor::matches` is a `StreamingIterator`). Plain AST walking of top-level nodes is fine; queries are optional.
   - **Top-level symbols only** (plus methods inside `impl`/class bodies as `SymbolKind::Method` named `Type::method` / `Class.method`):
     - Rust: `fn`, `struct`, `enum`, `trait`, `type`, `const`/`static`, `mod`; `exported` = has `pub` visibility.
     - TS/TSX/JS: `function`, `class`, `interface`, `type`, `enum`, top-level `const/let/var` (arrow functions → `Function`); `exported` = inside `export`/`export default`.
     - Python: module-level `def`, `class`, simple assignments (`Variable`); `exported` = name has no leading `_`.
     - Go: `func`, methods (`Recv.Name`), `type` (struct → `Struct`, interface → `Interface`, else `TypeAlias`), `const`, `var`; `exported` = capitalized.
   - `content_hash`: stable hex hash of the definition text with whitespace runs collapsed (CRLF/LF/indent-insensitive). No new dependency — implement FNV-1a 64 or similar by hand.
   - **Imports:** Rust `use` paths + `mod x;`; TS/JS `import`/`export ... from`/`require()`; Python `import`/`from ... import`; Go `import` specs. `index_source` leaves `resolved_files` empty. `index_file`/`index_workspace` resolve against files under `root`:
     - TS/JS relative specifiers with extension + `/index.*` probing; Python relative and absolute dotted modules (`pkg/mod.py`, `pkg/mod/__init__.py`); Rust `crate::a::b::Sym` / `super::` / `self::` / `mod x;` → `src/a/b.rs`, `src/a/b/mod.rs`, `src/a.rs` (walk down the path until a file matches; nearest `src/` or crate root); Go: import path suffix-matched to a directory under `root` → all its non-test `.go` files.
   - Syntax errors: best-effort partial index, never panic. Unsupported extension → `RlyError::InvalidArgument` from `index_source`, `Ok(None)` from `index_file`.
   - `index_workspace` skips `.git`, `.relay`, `target`, `node_modules`, `.venv`, `dist`, `build`, `__pycache__` (use `std::fs` recursion; `walkdir` is not a dependency of this crate).
2. **`SoftLeaseEngine`** — implement exactly the doc-comment semantics in `lease.rs`: `changed_symbols`, `record_file_change` (normalize CRLF→LF before whole-file comparison; preserve lease `id`/`acquired_at_ms` for symbols that stay leased; `StateStore::replace_semantic_leases`), `check_edit` (DirectSymbol / SameFile / ImportCoupled with `imported_names` filtering, own leases never collide, `message = format_semantic_alert(...)`), `coupled_workspaces`.
3. **Tests** (in `crates/rly-gate/src/`, new test module files; keep the existing 27 tests green): per-language symbol + import extraction (5 languages incl. TSX), `exported` flags, hash stability under reformatting and change detection on signature edits, import resolution on temp-dir fixtures for each language, syntax-error tolerance, lease lifecycle (acquire → update → release on revert), all three collision kinds, self-collision exclusion, exact spec alert text. Use `SqliteStateStore::open_in_memory()` for a real store.

### 3.2 `gate-semantic` — `crates/rly-daemon/src/**`
Build on `rly_gate::{SoftLeaseEngine, TreeSitterIndexer}` (stubbed now, implemented in parallel by `vcs-core` — code against the locked signatures; your unit tests may inject a fake `SymbolIndexer` via `SoftLeaseEngine::with_indexer` until the real one lands).

1. **Soft-lease service (`src/leases.rs`)** on `DaemonState` (add `soft_leases: Arc<SoftLeaseEngine>`):
   - `touch(workspace, file_path)`: resolve workspace, convert to workspace-relative path (`rel_path_under`), read current file, read base via `git.read_tree_file(&ws.base_tree_sha, rel)`, call `record_file_change`, broadcast `DaemonEvent::LeaseUpdated`, then call `coupled_workspaces` against the other active workspaces and for each new collision persist a `SemanticAlert` (`insert_semantic_alert`), post its `message` on `#ast-alerts` (from `SOFT_LEASE_AGENT`) and broadcast `DaemonEvent::SemanticAlert`. De-duplicate: never re-emit an alert for the same `(lease_id, target_agent_id, target_file)`.
   - Ignore paths under `.git`, `.relay`, `target`, `node_modules` and anything not under a registered workspace.
2. **Debounced `notify` watcher (`src/watcher.rs`)**: when `config.semantic.enabled`, watch `.relay/workspaces/` recursively (create the dir if missing); coalesce events per path over `watch_debounce_ms`; map each changed path to its workspace and call the same `touch` path. Runs on a background task, stops on daemon shutdown, must never crash the daemon (log and continue). Works on Windows (`ReadDirectoryChangesW`).
3. **Symbol/import-aware `POST /api/v1/hook/pre-edit`**: resolve the editing agent's workspace (`req.workspace`, else workspace whose `agent_id` matches), call `check_edit`, fill `collisions`; persist/emit a `SemanticAlert` per new collision (same de-dup); `injected_context` = collision `SEMANTIC ALERT` lines first, then pinned `#team-decisions` (existing format preserved when there are no collisions — existing Slice 2 hook tests must stay green); `allow = !(block_on_collision && !collisions.is_empty())`. `alerts` = `#ast-alerts` messages relevant to this agent. Requests without `file_path` or without a resolvable workspace behave exactly as in Slice 2.
4. **REST + JSON-RPC:** `GET ROUTE_LEASES` (`LeasesQuery` filters), `POST ROUTE_LEASES_TOUCH`, `POST ROUTE_LEASES_RELEASE`, `GET ROUTE_ALERTS` (`AlertsQuery`), `GET ROUTE_GATE_HEAL` (`SelfHealResponse`), plus `RPC_*` method names on `/rpc`. All behind bearer auth.
5. **Automated Shadow Gate + closed-loop self-heal (`src/selfheal.rs`)**:
   - When `config.gate.auto_run` and a checkpoint is recorded with `ready_for_gate = true` (REST, RPC, MCP path — all go through `DaemonState::checkpoint`), schedule a background gate run (the checkpoint response returns immediately; runs are serialized; a run requested while one is in flight triggers exactly one follow-up run). Manual `POST /api/v1/gate/run` keeps working and feeds the same post-processing.
   - Post-process every `GateRunOutcome`:
     - `Integrated`: release that workspace's leases (`release_workspace`, broadcast `LeaseUpdated` with empty leases), and if the agent had a failure streak mark `SelfHealPhase::Healed` (`healed_state_id`), post a healed notice on `#gate-events`, reset attempts.
     - `Failed` / `Conflict` and `config.gate.self_heal`: build `GateDiagnostic::from_report`, increment attempts; if `attempts <= max_self_heal_attempts`: post `format_self_heal_prompt` to `dm:<agent>` and a summary to `#gate-events`, and if the agent is live call `RuntimeBackend::send_prompt(agent, prompt)` (`prompt_delivered = true` on success; failure to deliver is not an error) → `AwaitingFix`. Otherwise → `Exhausted`: post an escalation to `dm:<lead>` (lead agent of the active team, if any) and `#gate-events`, stop prompting.
     - Broadcast `DaemonEvent::SelfHeal { status }` on every transition; keep existing `consecutive_gate_failures` telemetry behaviour (Slice 2 handoff trigger at 2 consecutive failures must still work).
   - The gate engine already posts its own `#gate-events` messages — do not duplicate them verbatim; self-heal messages are additional and start with `SELF_HEAL_PROMPT_PREFIX` / a clear `SELF-HEAL` tag.
   - The loop closes naturally: the worker's next `ready_for_gate` checkpoint triggers the next auto run.
6. **Tests** (`src/tests.rs` or new test modules; keep existing 15 green): touch → leases + `LeaseUpdated`; coupled touch → `#ast-alerts` + `/api/v1/alerts`; pre-edit collisions + block mode; watcher picks up a real file write within a timeout; auto gate run on ready checkpoint; failed gate → DM + `#gate-events` + mock `send_prompt` received the prompt; fix + re-checkpoint → `Healed`; `Exhausted` after max attempts; `auto_run = false` preserves manual behaviour.

### 3.3 `cli-tui` — `crates/rly-runtime/src/adapters/ephemeral.rs`, `crates/rly-mcp/src/**`, `crates/rly-cli/src/**`
1. **`DaemonHttpClient` (`rly-mcp/src/client.rs`)**: `leases(&LeasesQuery) -> LeasesResponse`, `lease_touch(&LeaseTouchRequest) -> LeaseTouchResponse`, `lease_release(&LeaseReleaseRequest) -> LeaseReleaseResponse`, `alerts(&AlertsQuery) -> Vec<SemanticAlert>`, `gate_heal() -> SelfHealResponse`.
2. **Hook shim (`rly-mcp/src/hook.rs` + CLI)**:
   - `rly hook pre-edit [--agent <id>] [--workspace <w>] [--file <p>] [--format text|json|claude|agy]`. Default `text` output and behaviour unchanged (Slice 2 tests green). Agent/workspace fall back to `RLY_AGENT_ID` / `RLY_WORKSPACE_ID` env; file/tool come from stdin hook JSON (`tool_input.file_path`, also `notebook_path`).
   - `--format claude`: emit the Claude Code PreToolUse hook JSON on stdout (`hookSpecificOutput` with `hookEventName: "PreToolUse"`, `permissionDecision` `allow`/`deny` + `permissionDecisionReason`, and the injected context delivered so the model actually sees it — verify the exact current schema against Claude Code hook docs; exit code 0). Emit nothing when there is no context and the edit is allowed. `--format agy`: the Antigravity equivalent (verify against `agy` hook docs/settings schema; if `agy` has no PreToolUse-equivalent hook, document that in code comments and fall back to the same JSON shape).
   - New `rly hook post-edit` (same flags): calls `lease_touch` for the edited file so leases are acquired immediately after an edit, independent of watcher latency. Silent, always exit 0.
   - Every hook path must be fail-open: no daemon, stale lock, timeout (keep the HTTP timeout short, ~2s) → exit 0, allow.
3. **Ephemeral `--settings` wiring (`rly-runtime/src/adapters/ephemeral.rs`)**: Claude settings get `PreToolUse` (`Edit|Write|MultiEdit|NotebookEdit`) → `rly hook pre-edit --format claude` and `PostToolUse` (same matcher) → `rly hook post-edit`; Antigravity settings get the equivalent in `agy`'s settings schema (write a vendor-appropriate file per `config.compute.cli`; keep the `settings_path`/`mcp_config_path` struct fields). Hook commands must carry agent id + workspace id, export `RLY_REPO_ROOT`, and invoke an absolute `rly` binary when resolvable (`RLY_BIN` env override → sibling `rly[.exe]` of the current executable → `rly` on `PATH`); quote paths safely for Windows. Never touch global user config. Keep existing ephemeral tests green; add tests for both vendors.
4. **CLI (`rly-cli/src/{cli,commands,format}.rs`)** — all with `--json`:
   - `rly leases [list] [--workspace <w>] [--agent <a>] [--file <p>]`, `rly leases touch <workspace> <file>`, `rly leases release <workspace> [--file <p>]`
   - `rly alerts [--agent <a>] [--since <id>]`
   - `rly gate heal` (self-heal table: agent, phase, attempts/max, last failed state, delivered) and include a self-heal + lease count summary in `rly daemon status` human output (do not change its `--json` shape beyond what `DaemonStatusResponse` serializes).
   - `rly init` default `relay.toml` should serialize the new `[semantic]`/`[gate]` sections only if that happens automatically via `RelayConfig` (you cannot edit `rly-core`; tell the Lead if the template needs a change).
   - These commands require a live daemon; print the existing "daemon not running" style error otherwise.
5. **Tests:** clap parsing for every new command/flag, formatter unit tests, hook format tests (claude/agy/text, fail-open), client tests in the existing style.

### 3.4 `qa-verifier` — `crates/rly-cli/tests/**`
Write the suites first against the locked contracts (they compile now against stubs: `cargo test -p rly-cli --no-run --offline`), then run them as implementations land. If a test fails because of an implementation bug, do **not** work around it or weaken the assertion — report it with the owning agent and a minimal repro. Reuse `tests/common/mod.rs` helpers (extend that file as needed; do not break existing suites).

1. `slice3_treesitter.rs`: `rly_gate::TreeSitterIndexer` multi-language extraction (Rust, TS, TSX, JS, Python, Go): symbols/kinds/`exported`/line spans, import edges + `resolved_files` on temp-dir fixtures, `content_hash` stable under whitespace/CRLF changes and changed on signature edits, syntax-error tolerance, unsupported extension handling.
2. `slice3_soft_leases.rs`: real `rlyd` on an ephemeral port + two workspaces (`worker-auth`, `worker-checkout`) over a TS (and a Rust) fixture where `checkout` imports `UserSession` from `auth/session`:
   - `POST /api/v1/leases/touch` after `worker-auth` edits `UserSession` → lease on `UserSession` in `GET /api/v1/leases`.
   - **`notify` watcher path:** a plain file write in a workspace (no touch call) produces the lease within a bounded poll (≤10s).
   - `POST /api/v1/hook/pre-edit` for `worker-checkout` on `session.ts` (SameFile) and on `checkout.ts` (ImportCoupled) returns `collisions` and the exact spec `SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession' (modified in src/auth/session.ts). Check rly-bus or coordinate before editing.` in `injected_context`; `#ast-alerts` bus channel and `GET /api/v1/alerts` contain it; WebSocket delivers `DaemonEvent::SemanticAlert`; the holder itself gets no collision; unrelated file → none; revert → lease released; `block_on_collision = true` → `allow = false`.
   - CLI: `rly leases --json`, `rly alerts --json`, `rly hook pre-edit --format text|claude` (stdin hook JSON) and `rly hook post-edit` acquire/announce correctly; hooks fail open with no daemon.
3. `slice3_ephemeral_hooks.rs`: `materialize_ephemeral_configs` for `claude` and `agy` spawn configs: settings contain PreToolUse → `rly hook pre-edit` and PostToolUse → `rly hook post-edit` with agent/workspace ids; nothing written outside `.relay/runtime/<agent>/`; adapters pass `--settings <that file>`; a mock CLI agent spawned through `rlyd` receives the `--settings` path whose JSON contains the hook.
4. `slice3_e2e_self_heal.rs` (**Slice 3 Exit Criteria E2E**), Rust fixture + real `rlyd` (`auto_run`/`self_heal` defaults) + mock stream-json agents (reuse the Slice 2 mock-agent scripts/approach):
   - Two parallel agents edit coupled symbols → both the hook path and `#ast-alerts` carry the soft-lease warning automatically (no manual gate/lease commands).
   - Worker B checkpoints `ready_for_gate = true` with a cross-file signature break → Shadow Gate runs **automatically**, quarantines B (`FAILED`), `#gate-events` + `dm:<B>` contain the compiler diagnostics (`format_self_heal_prompt` text incl. the real `cargo check`/verification error), `GET /api/v1/gate/heal` shows `awaiting_fix` attempt 1, and the live mock agent actually **received the prompt** on stdin (assert via the mock's recorded input file).
   - B's fix is written to its workspace and re-checkpointed ready → gate auto-runs again → `VERIFIED_INTEGRATED`, heal phase `healed`, B's leases released, shadow queue green; a second broken round first (attempt 2) is encouraged to prove iteration "until green".
   - `max_self_heal_attempts` exhaustion → `exhausted` + Lead escalation DM.
   - Clean shutdown: no orphan processes, `.relay/daemon.json` removed.
5. Keep the verification command fast (prefer a tiny script/`rustc --emit=metadata`-style check or the existing fixture approach used in `slice1_e2e.rs`) so the suite stays well under a minute.

---

## 4. Stage 2 & Stage 3 — Integration, Verification & Sign-Off

1. Monitor via `herdr agent list` / `wait` / `read` (re-check `agy` agents that report `idle` while background commands run).
2. Lead reviews diffs per crate for ownership violations and contract drift; runs:
   - `cargo clippy --workspace --all-targets --offline -- -D warnings`
   - `cargo test --workspace --offline`
   - `cargo build --workspace --offline`
3. Targeted fix loops routed to the owning agent until 100% green (120 baseline + all Slice 3 tests, 0 warnings).
4. Live Windows smoke test with `target\debug\rly.exe` + `rlyd.exe` in a temp repo: `rly init`, two workspaces, live `rlyd`, edit → `rly leases`, `rly hook pre-edit` alert, `rly alerts`, ready checkpoint → automatic gate failure → `rly gate heal` / `rly bus read "#gate-events"`, fix → green, clean shutdown (start and stop `rlyd` in the same command).
5. Commit the verified Slice 3 milestone and report results.
