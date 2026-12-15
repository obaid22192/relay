# Project Specification: Relay (`rly`)

**A Cross-Platform, Verification-Gated Multi-Agent Runtime, Semantic State Engine, and Git Compiler**

---

## 1. Executive Summary & Core Thesis

Existing multi-agent coding tools fall into two incomplete categories:

- **Workspace / Worktree Wrappers:** Spin up isolated Git worktrees per agent, duplicating build caches, leaving humans to untangle massive merge conflicts and silent cross-file breakages, and forcing autonomous exploration into human Git workflows.
- **Single-Vendor Harnesses & Terminal Multiplexers:** Either lock teams into one model vendor with opaque session compaction, or wrap opaque terminal PTYs with no awareness of code symbols, build health, context degradation, or cross-agent memory.

**Relay (`rly`)** unifies two complementary halves into a single **closed-loop architecture**:

1. **Verification-Gated Multi-Agent Integrator:** An agent-native state graph (**AgentVCS** backed by hidden Git plumbing + SQLite), fast syntax-level soft leases, and a **Sequential Speculative Shadow Merge Queue** that catches cross-file breakages *before* anything touches a human Git branch.
2. **Cross-Vendor Team Runtime:** Reusable multi-agent team blueprints orchestrating **Claude Code (`claude`)**, **Antigravity CLI (`agy`)**, and other coding CLIs together—backed by structured event streaming, deterministic **`Checkpoint → HandoffBrief → Respawn`** context/compute transitions, and an audited inter-agent communication bus (`rly-bus`) with pinned memory (`#team-decisions`).

Together, they form a closed feedback loop: immutable `StateNode`s anchor `HandoffBrief`s and team decisions, while Shadow Gate compiler errors and AST lease alerts push straight back into `rly-bus` so agents self-correct automatically before human review.

**Platform Guarantee:** Designed **cross-platform from Day 1** across **Windows (primary development OS), macOS, and Linux**—avoiding Unix-only IPC, fragile PTY scraping, or macOS-only filesystem assumptions.

---

## 2. Core Innovation 1: Agent-Native State Engine ("AgentVCS")

### 2.1 Why Raw Git Worktrees Fail Autonomous Agents

1. **Commit Granularity Mismatch:** Agents perform dozens of speculative micro-edits, run failing tests, and backtrack. Standard `git commit` pollutes branch history; avoiding commits destroys intermediate rollback points.
2. **Line-Level Blindness:** Git merges text lines, not contracts. Agent A can alter a signature in `auth.ts` while Agent B calls the old signature in `checkout.ts`—producing a clean Git merge and a broken build.
3. **Cache & Worktree Thrashing:** Duplicating `node_modules`, Rust `target/`, or `.venv` across 5–10 worktrees wastes gigabytes and causes cold rebuilds.
4. **Missing Provenance:** Standard commits record *what lines changed*, not *which agent/CLI/model* wrote them, *which handoff* preceded them, or *whether verification passed* at that exact snapshot.

### 2.2 Architecture: Git Plumbing (`refs/relay/*`) + Unified SQLite WAL Store

Rather than reinventing a custom VCS (and re-implementing `.gitignore`, symlinks, Windows `core.autocrlf`, long paths, and 3-way merge algorithms from scratch), `rly-core` uses **Git's battle-tested object database as a hidden content-addressed store** paired with **one transactional SQLite WAL database (`.relay/relay.db`)**:

- **Zero Repository Pollution:** All Relay snapshots live inside `.git/objects` pinned under private refs (`refs/relay/nodes/<state_id>`, `refs/relay/shadow/main`). `git status`, `git branch`, and `git log` remain 100% untouched.
- **Instant Checkpoints (`rly checkpoint`):** Uses a private `GIT_INDEX_FILE` (`.relay/indexes/<workspace_id>`) and `GIT_WORK_TREE=<workspace>` to run `git add -A` + `git write-tree`, producing a content-addressed tree SHA in milliseconds while honoring `.gitignore`, file modes, and OS line endings.
- **Instant Rewinds & Hypothesis Forks (`rly rewind` / `rly fork`):** Uses `git read-tree --reset -u <tree_sha>` to restore tracked files instantaneously without disturbing ignored dependency or build caches.
- **In-Memory 3-Way Merges:** Uses `git merge-tree --write-tree --merge-base=<base> <shadow> <agent>` to compute exact 3-way merges *purely in memory* without touching disk.
- **Unified Metadata & Provenance (`.relay/relay.db`):** A single SQLite database in WAL mode stores `state_nodes` (linking `state_id` → `git_tree_sha`), `handoff_briefs`, `bus_messages`, `semantic_leases`, `verification_runs`, and `compute_events` in one atomic transaction log—preventing split-brain between state history and bus history.
- **Git Projection Compiler (`rly promote`):** Compiles verified `StateNode` chains into clean, logical, bisectable Git commits via `git commit-tree` with structured provenance trailers (`Agent-Id:`, `Agent-Cli:`, `Team-Blueprint:`, `Verified-By:`, `Relay-State:`). Ephemeral `refs/relay/*` are garbage-collected when tasks close.

### 2.3 Cross-Platform Workspace Materializer (`WorkspaceDriver`)

Each agent runs in an isolated working directory (`.relay/workspaces/<agent_id>/`) materialized via a platform-aware driver:

1. **Tracked Source Materialization:**
   - **macOS (APFS):** `clonefile` CoW snapshots.
   - **Linux (Btrfs / XFS):** `FICLONE` reflink snapshots.
   - **Windows (ReFS / Dev Drive):** `FSCTL_DUPLICATE_EXTENTS_TO_FILE` block cloning.
   - **Universal Fallback (Windows NTFS / Linux ext4):** Fast parallel checkout/copy of *tracked source files only* (ignoring build artifacts; typically <200ms). Always enables `core.longpaths=true` and safe extended-path normalization on Windows.
2. **Concurrency-Safe Build & Dependency Cache Policy:**
   - **Never mount mutable build directories (like Rust `target/`) read-only**—parallel builds lock and write metadata continuously.
   - **Global Shared Caches (Env Injection):** Automatically configure safe shared caches (`RUSTC_WRAPPER=sccache` / `SCCACHE_DIR`, `PNPM_STORE_DIR`, `UV_CACHE_DIR`, `GOMODCACHE`).
   - **Opt-In Dependency Linking (`node_modules`, `.venv`):** Uses **NTFS Directory Junctions** on Windows (requires **no Administrator privileges or Developer Mode**) and symlinks on Unix. If an agent mutates `package.json` or lockfiles, `rlyd` detects it and detaches that workspace to a local install.
3. **Real-World Isolation Guards (`relay.toml`):**
   - `copy_ignored = [".env", ".env.local"]` copies required gitignored local config/secrets into each workspace.
   - Deterministic `RLY_WORKSPACE_ID` and `RLY_PORT_OFFSET` (e.g., `+100`, `+200`) env vars injected per workspace so parallel dev servers and integration tests don't collide on localhost ports.

---

## 3. Core Innovation 2: Two-Tier Semantic Engine & Speculative Shadow Gate (`rly-gate`)

Tree-sitter is a fast syntax parser, not a full cross-file type checker. Relay therefore splits semantic safety into **two deliberate tiers** rather than building a brittle custom compiler per language:

### 3.1 Tier 1 — Heuristic Soft Leases (Tree-sitter)
- `rlyd` watches active workspaces via `notify` (debounced) and runs incremental **Tree-sitter** queries (TypeScript/JS, Rust, Python, Go first) to index:
  - **Exported / Top-Level Symbol Definitions:** Functions, structs, classes, interfaces, type aliases.
  - **Direct Import / Module Edges:** Which files import which modules.
- **Proactive Soft Leases:** When Agent A modifies `UserSession` in `src/auth/session.ts`, `rlyd` acquires a soft lease on `UserSession`. If Agent B prepares to edit `session.ts` or any file importing it, `rlyd` pushes an alert via `rly hook` (`PreToolUse`) and `#ast-alerts`:
  > `SEMANTIC ALERT: 'worker-auth' holds an active lease on 'UserSession' (modified in src/auth/session.ts). Check rly-bus or coordinate before editing.`

### 3.2 Tier 2 — Sequential Speculative Shadow Merge Queue ("The Gate")
- `rlyd` maintains a single persistent `.relay/shadow/` workspace anchored at `refs/relay/shadow/main` (keeping incremental compiler caches warm).
- **Queue Discipline:** Workspaces enter the Shadow Queue **only when marked `READY`** (explicit milestone, task completion, or green local check)—never on noisy mid-edit saves. Verification runs behind a configurable semaphore (`max_parallel_verifiers = 1`) to avoid saturating local CPU/RAM.
- **Unambiguous Incremental Attribution:**
  1. Pop next `READY` `StateNode` `A` from the queue.
  2. Run in-memory `git merge-tree` of `shadow-main` + `A`.
  3. **Textual Conflict:** Quarantine `A` (`CONFLICT`), post conflicting files/hunks to `rly-bus` (DM to `A` + Lead), and move to next candidate.
  4. **Clean Merge:** Materialize merged tree into `.relay/shadow/` and run the repo's real fast verification command from `relay.toml` (e.g., `tsc --noEmit`, `cargo check`, `go vet`, targeted unit tests).
  5. **Pass:** Advance `shadow-main` to the merged tree; mark `A` as `VERIFIED_INTEGRATED`.
  6. **Fail:** Blame is **100% unambiguous (`A` broke `shadow-main`)**. Quarantine `A` (`FAILED`), route exact compiler/test diagnostics back to `A` via `rly-bus`, and evaluate the next candidate `B` against the last green `shadow-main`.
- **Gate Enforcement:** `rly promote` only promotes `VERIFIED_INTEGRATED` subgraphs into the canonical Git repository.

---

## 4. Core Innovation 3: Cross-Vendor Team Blueprints & Dual-Mode CLI Adapters (`rly-runtime`)

### 4.1 Dual-Mode CLI Adapter Architecture

Blindly scraping ANSI terminal output from PTYs is brittle across CLI updates and Windows ConPTY. Instead, `rly-runtime` implements a clean **`AgentAdapter` trait** with two execution modes:

1. **Structured Event Mode (Default for autonomous workers, verifiers, and leads):**
   - Invokes each CLI's native machine-readable streaming protocol so `rlyd` receives **exact token usage, cache hit metrics, tool calls, session IDs, and deterministic turn completion** with zero ANSI parsing.
   - **Day-1 Priority Adapters (Verified CLI Capabilities):**
     - **`ClaudeAdapter` (`claude`):** Uses `-p --input-format stream-json --output-format stream-json` for persistent multi-turn NDJSON streaming; `--model <model>` + `--effort <low|medium|high|xhigh|max>`; ephemeral `--mcp-config` and `--settings` (injecting `rly-mcp` and `rly hook` without mutating user config); `--append-system-prompt` for `HandoffBrief`/`#team-decisions`; `--resume <session_id>` for interactive takeover.
     - **`AntigravityAdapter` (`agy`):** Uses `-p --input-format stream-json --output-format stream-json` (or `agy acp` stdio Agent Client Protocol); `--model <model>` + `--effort <none|low|medium|high|xhigh|max>` + `--mode <accept-edits|auto|plan>`; ephemeral `--settings` (never saved to disk); `--json-schema` for strict structured `HandoffBrief` generation; `--resume <conversation_id>` for interactive takeover.
   - **Extensible Adapters (Post-v1):** `CodexAdapter` (`codex exec --json`), `GeminiAdapter`, `OpenCodeAdapter`.
2. **Interactive PTY Mode (`GenericPtyAdapter` & `rly attach`):**
   - Uses `portable-pty` (ConPTY on Windows, POSIX PTY on macOS/Linux) for unsupported CLIs or when a human interactively attaches to take over a running/resumable agent (`rly attach <agent_id>`).
3. **Cross-Platform Process Tree Hygiene:**
   - **Windows:** Every spawned agent runs inside a **Windows Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so termination cleanly reaps all descendant build/test/server processes.
   - **Unix:** Isolated process groups (`setpgid`) with group termination.

### 4.2 Reusable Team Blueprints (`.relay/teams/*.toml`)

Teams are stored in `.relay/teams/*.toml` (repo-shared) and `~/.config/relay/teams/*.toml` (user library; `%APPDATA%\relay\teams\` on Windows):

- **Roles:**
  - `lead`: Decomposes objectives, assigns symbol/file scopes, pins architectural decisions, supervises escalations.
  - `worker`: Executes scoped tasks in isolated workspaces (`persistent = true|false`).
  - `verifier`: Runs audits, edge-case tests, and contract checks on `VERIFIED_INTEGRATED` or candidate nodes.
- **Governance Modes:**
  - `autonomous`: Auto-spawns workers, executes `Checkpoint → Brief → Respawn` on context thresholds, and escalates compute within `relay.toml` budget guardrails.
  - `supervised`: Pauses before context resets, compute escalations, or worker spawns for one-key user approval.

#### Example Blueprint (`.relay/teams/feature-squad.toml`)

```toml
[team]
name = "Feature Squad"
description = "1 Lead Architect + 2 Scoped Workers + 1 Cross-Vendor Verifier"
mode = "autonomous" # "autonomous" | "supervised"

[[agents]]
name = "lead-architect"
role = "lead"
cli = "claude"
default_model = "opus"
default_effort = "high"
can_spawn = true
can_adjust_compute = true

  [agents.context_policy]
  warn_at = 0.70
  compact_at = 0.82
  strategy = "auto_handoff_respawn" # "auto_handoff_respawn" | "supervised_handoff" | "manual"

[[agents]]
name = "worker-backend"
role = "worker"
cli = "claude"
default_model = "sonnet"
default_effort = "medium"
can_spawn = false
can_adjust_compute = true

  [agents.context_policy]
  warn_at = 0.75
  compact_at = 0.85
  strategy = "auto_handoff_respawn"

[[agents]]
name = "verifier-qa"
role = "verifier"
cli = "agy"
default_model = "gemini-3-pro"
default_effort = "high"
persistent = true
```

---

## 5. Core Innovation 4: Context Handoff & Unified Compute Switching

Rather than relying on brittle PTY slash-command injection (`/clear`, `/model`)—which fails across vendors and races with active generation—Relay unifies **context resets**, **reasoning-effort changes**, and **cross-vendor model switching** into **one deterministic runtime primitive**:

### `Checkpoint → HandoffBrief → Respawn`

1. **Trigger:** Fires automatically when `rlyd` detects context pressure (`tokens_used / context_window >= compact_at`), repeated verification failures (e.g., 2 consecutive Shadow Gate failures), an agent calling `rly_handoff`, or a user running `rly handoff <agent>` / `rly compute <agent> --cli agy --model ... --effort high`.
2. **Anchor State:** `rlyd` checkpoints the workspace to an immutable `StateNode` (`S_k`).
3. **Compile Bounded `HandoffBrief` (<4,000 tokens):** Validated against a JSON Schema (using `--json-schema` where supported) combining `pinned_objective`, verified `StateNode` progress, pinned `#team-decisions`, `ruled_out_dead_ends` (abandoned forks/errors), and `next_immediate_actions`.
4. **Clean Respawn:** `rlyd` terminates the old process (reaping its OS job/process group) and spawns the target CLI/model/effort tier in the **same workspace at `S_k`**, seeding its fresh context window with the `HandoffBrief` + `#team-decisions`.

```json
{
  "handoff_id": "hf_9a82c1",
  "agent_id": "worker-backend",
  "anchored_state_node": "S4_8f91c2b",
  "pinned_objective": "Implement OAuth2 + PKCE login and update Checkout session consumers",
  "verified_progress": [
    "S2v: AuthSession struct & PKCE verifier integrated in shadow-main (tests passing)"
  ],
  "pinned_decisions": [
    "#dec-01: Use Zod schemas at all API boundaries"
  ],
  "ruled_out_dead_ends": [
    "Fork S3a (Redis session store) abandoned due to stateless edge runtime constraint"
  ],
  "next_immediate_actions": [
    "Fix CheckoutHeader type mismatch reported in Gate Run #14 and call rly_checkpoint(ready=true)"
  ]
}
```

**Why this matters:** A Sonnet worker stuck on a race condition can escalate seamlessly to Opus—or hand off to an `agy` verifier—preserving every verified edit, architectural decision, and dead end while starting with a 100% clean context window.

---

## 6. Core Innovation 5: Audited Bus (`rly-bus`) & Daemon-Push Enforcement

LLMs inconsistently call optional coordination tools when deep in debugging loops. Relay therefore shifts safety and coordination from **Agent-Pull** to **Daemon-Push**:

### 6.1 `rly-bus` Channels (Stored in `.relay/relay.db`)
- **Direct Messages (`dm:<agent>`):** Point-to-point technical Q&A and task delegation.
- **`#team-decisions` (Pinned Workspace Memory):** Architectural invariants automatically re-injected into every newly spawned worker and every post-handoff respawn.
- **`#ast-alerts`:** Automatic soft-lease collision alerts emitted by `rly-gate`.
- **`#gate-events`:** Shadow Merge Queue results, textual conflict reports, and compiler diagnostics routed back to the responsible agent and Lead.
- **`#handoffs`:** Immutable audit trail of every `HandoffBrief` and compute transition, linked to its exact `StateNode` ID.

### 6.2 Daemon-Push vs. Minimal Agent Tool Surface

| Responsibility | Owner | Mechanism |
| :--- | :--- | :--- |
| Frequent checkpoints | **`rlyd` (Automatic)** | Auto-checkpoint on turn completion and debounced filesystem quiet windows |
| Soft-lease & decision delivery | **`rlyd` (Push)** | Ephemeral CLI hook shim (`rly hook pre-edit`) injects active `#ast-alerts` & `#team-decisions` directly into tool context before file edits |
| Context & error-loop telemetry | **`rlyd` (Deterministic)** | Parsed from `stream-json` usage/error events → triggers handoff/escalation (or approval prompt in `supervised` mode) |
| Explicit coordination | **Agent (Minimal MCP)** | 6 focused MCP tools (below) instead of a bloated toolset |

---

## 7. Cross-Platform System Architecture & 6-Crate Monorepo

### 7.1 Single Source of Truth Daemon (`rlyd`)
- **Cross-Platform IPC:** Localhost **HTTP/JSON-RPC + WebSocket** (`127.0.0.1:<port>`, default `7501` or ephemeral) authenticated via a per-session random bearer token written to `.relay/daemon.json` (user-only Windows file ACL / Unix `0600`).
- **Why HTTP+WS over `127.0.0.1`?** Identical behavior across Windows, macOS, and Linux (zero Unix-socket vs. Windows-named-pipe divergence); powers `rly` CLI, `ratatui` TUI, `rly-mcp`, `rly hook`, and a future Web/Tailscale SPA over one typed API.
- **Stale Daemon Hygiene:** `.relay/daemon.json` records PID, port, start timestamp, and repo root; CLI commands auto-detect and reap crashed daemon locks cleanly.

### 7.2 Streamlined Rust Workspace (6 Focused Crates)

```text
relay/
├── Cargo.toml
└── crates/
    ├── rly-core/      # SQLite WAL store, Git-plumbing StateNode DAG, WorkspaceDriver (Win/Mac/Linux), relay.toml
    ├── rly-gate/      # Tree-sitter soft leases, Sequential Shadow Merge Queue, Git commit compiler
    ├── rly-runtime/   # CLI Adapters (ClaudeAdapter, AntigravityAdapter, GenericPtyAdapter), Job Objects, Handoff/Compute router
    ├── rly-mcp/       # Minimal MCP stdio bridge -> rlyd HTTP API + `rly hook` CLI shim
    ├── rly-daemon/    # `rlyd` background server (HTTP/WS API, rly-bus, file watcher, telemetry/escalation loop)
    └── rly-cli/       # `rly` CLI + `ratatui` TUI dashboard (thin client over rlyd)
```
*(Optional `web/` SPA is deferred to Slice 4 and consumes the exact same `rlyd` HTTP/WS API.)*

---

## 8. Core Data Schemas & Interfaces

### 8.1 Core Rust Schemas (`rly-core`)

```rust
pub struct StateNode {
    pub id: String,                      // Short sortable ULID/UUID
    pub git_tree_sha: String,            // Content-addressed Git tree in refs/relay/nodes/<id>
    pub parents: Vec<String>,            // 1 parent for linear step, 2+ for Shadow merges
    pub workspace_id: String,
    pub agent_id: String,
    pub role: AgentRole,                 // Lead | Worker | Verifier
    pub compute: ComputeProfile,         // { cli: String, model: String, effort: EffortLevel }
    pub timestamp_ms: u64,
    pub intent: String,
    pub handoff_id: Option<String>,      // Links post-respawn node to its HandoffBrief
    pub ready_for_gate: bool,
    pub touched_symbols: Vec<SymbolRef>,
    pub verification: VerificationState, // Unverified | Queued | Integrated(Report) | Conflict(Report) | Failed(Report)
}

pub struct HandoffBrief {
    pub id: String,
    pub agent_id: String,
    pub anchored_state_id: String,
    pub pinned_objective: String,
    pub verified_progress: Vec<String>,
    pub pinned_decisions: Vec<String>,
    pub ruled_out_paths: Vec<String>,
    pub next_actions: Vec<String>,
    pub token_count: usize,
}

pub struct AgentMessage {
    pub id: String,
    pub channel: String,                 // "dm:<target>" | "#team-decisions" | "#ast-alerts" | "#gate-events" | "#handoffs"
    pub from_agent: String,
    pub state_node_id: String,
    pub pinned: bool,
    pub body: String,
    pub timestamp_ms: u64,
}
```

### 8.2 Minimal MCP Tool Surface (`rly-mcp`)

1. `rly_checkpoint(summary: string, ready_for_gate?: boolean)` — Create a named `StateNode` and optionally submit to the Shadow Merge Queue.
2. `rly_rewind(state_id: string)` / `rly_fork(name: string)` — Restore workspace to a prior `StateNode` or branch a hypothesis.
3. `rly_bus_post(target: string, message: string, pin_decision?: boolean)` — Send DM or pin a `#team-decisions` invariant.
4. `rly_bus_read(channel?: string, since_id?: string)` — Read recent messages, `#ast-alerts`, and `#gate-events`.
5. `rly_handoff(summary: string, ruled_out: string[], next_actions: string[])` — Voluntarily trigger `Checkpoint → HandoffBrief → Respawn`.
6. `rly_team_control(action: "spawn"|"escalate"|"pause", ...)` *(Lead-only)* — Spawn scoped workers or request compute/CLI escalation within policy guardrails.

### 8.3 CLI Surface (`rly-cli`)

```sh
rly init                                                # Initialize .relay/ and relay.toml in any Git repo
rly up --team feature-squad                             # Start rlyd with a reusable Team Blueprint
rly team list | create | export                         # Manage team blueprints
rly run --cli claude --model sonnet "Task..."           # Spawn an ad-hoc agent in an isolated workspace
rly attach <agent_id>                                   # Interactive PTY takeover / resume session
rly tui                                                 # Open ratatui terminal dashboard
rly handoff <agent_id> [--edit]                         # Trigger HandoffBrief + respawn
rly compute <agent_id> --cli agy --model ... --effort high # Escalate or switch CLI/model/effort via respawn
rly bus send "#team-decisions" "Use Zod v4"             # Pin a directive to all agents
rly log                                                 # Inspect AgentVCS State DAG & Gate status
rly rewind <state_id>                                   # Rewind workspace to prior StateNode
rly promote [workspace_id]                              # Compile verified shadow-main / subgraph into clean Git commit(s)
```

---

## 9. Vertical-Slice Implementation Roadmap

Each slice ships a complete, independently testable vertical increment rather than building six disconnected subsystems in parallel.

### Slice 1 — AgentVCS & Speculative Shadow Gate (`rly-core` + `rly-gate` + CLI)
- Git-plumbing `StateNode` DAG (`refs/relay/*`, `write-tree`, `read-tree`, `merge-tree --write-tree`) + SQLite WAL `.relay/relay.db`.
- Cross-platform `WorkspaceDriver` (Windows NTFS/ReFS + NTFS Junctions + `core.longpaths`, macOS APFS, Linux Btrfs/ext4, `copy_ignored`, `RLY_PORT_OFFSET`).
- Sequential Speculative Shadow Merge Queue (`.relay/shadow/`) with `max_parallel_verifiers = 1` and `rly promote` with provenance trailers.
- **Exit Criteria:** Run two parallel workspaces on Windows, intentionally introduce a cross-file signature break in one, verify the Shadow Gate catches and quarantines the broken workspace with unambiguous blame while cleanly promoting the passing workspace to Git.

### Slice 2 — Cross-Vendor Runtime, `rly-bus` & Handoff Engine (`rly-daemon` + `rly-runtime` + `rly-mcp`)
- `rlyd` localhost HTTP/JSON-RPC + WS server with token auth.
- `ClaudeAdapter` (`claude -p --input-format stream-json --output-format stream-json`) + `AntigravityAdapter` (`agy -p --input-format stream-json --output-format stream-json`) + `GenericPtyAdapter`, wrapped in Windows Job Objects / Unix process groups.
- `.relay/teams/*.toml` loader, `rly-bus` + `#team-decisions`, live token/cost telemetry, and deterministic `Checkpoint → HandoffBrief → Respawn` for context resets and cross-vendor escalation.
- **Exit Criteria:** Run a `claude` + `agy` squad on a real task, trigger a context handoff and a cross-vendor escalation, and verify zero lost edits, preserved `#team-decisions`, and clean process teardown on Windows.

### Slice 3 — Daemon-Push Soft Leases & Closed-Loop Self-Healing
- Tree-sitter exported-symbol & import-edge indexer (`rly-gate`).
- Ephemeral `rly hook` injection into Claude Code & Antigravity sessions so `#ast-alerts` and `#team-decisions` push automatically before edits.
- Automated Shadow Gate → `rly-bus` diagnostic routing so quarantined workers receive compiler errors and iterate until green.
- **Exit Criteria:** Two parallel agents modifying coupled symbols receive automatic soft-lease warnings; a Gate breakage automatically routes compiler diagnostics back to the offending worker until the Shadow Queue turns green.

### Slice 4 — Operator Surfaces (`ratatui` TUI + Optional Web/Mobile SPA)
- `rly tui` live dashboard (State DAG, Shadow Gate queue, per-agent token/effort gauges, one-key Handoff/Escalate/Promote, `rly attach`).
- Optional static Web/Mobile Workstation SPA served by `rlyd` for remote/Tailscale monitoring.

---

## 10. Master Architectural Directives

1. **Hide AgentVCS behind Git plumbing—never pollute user branches or rely on `git worktree`:** Keep all ephemeral states in `refs/relay/*` + `.relay/relay.db` and compile strictly verified states into clean Git commits via `rly promote`.
2. **Cross-platform parity from Day 1 (Windows, macOS, Linux):** Use localhost HTTP/WS IPC with per-session tokens, Windows Job Objects / Unix process groups, NTFS Junctions (no Admin required), `core.longpaths=true`, and pluggable CoW/fallback workspace drivers.
3. **Prefer structured CLI streams over PTY scraping:** Drive `claude` and `agy` via native `stream-json` / ACP protocols with ephemeral `--settings` injection; reserve PTYs for `rly attach` and generic fallback CLIs.
4. **Unify context resets and compute switching via `Checkpoint → HandoffBrief → Respawn`:** Never attempt fragile live PTY keystroke hacks for `/clear` or cross-vendor model changes; always anchor handoffs to an immutable `StateNode` and re-inject `#team-decisions`.
5. **Daemon-Push over LLM discipline:** Automate checkpointing, soft-lease warnings (`rly hook`), and token/error-loop triggers inside `rlyd` rather than assuming agents will remember to poll optional MCP tools.
6. **Keep `rlyd` as the single source of truth:** `rly` CLI, `rly tui`, `rly-mcp`, `rly hook`, and any future `web/` SPA must remain thin clients over `rlyd`'s typed HTTP/WS API.
