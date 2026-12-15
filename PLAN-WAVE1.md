# Relay (`rly`) — Wave 1 (Slice 1) Lead Execution Plan

**Repository:** `C:\Users\obaid\Documents\Projects\relay`
**Authoritative Spec:** `C:\Users\obaid\Documents\Projects\relay\Relay-idea.md`
**Environment Verified:** Windows | `git 2.44.0` (supports `git merge-tree --write-tree`) | `rustc 1.99.1` | `cargo 1.99.1` | `herdr.exe` v0.9.5

---

## 1. Live Team Topology (Herdr Workspace `w5` — `relay`)

The Lead agent runs in **`w5:p1`** (tab `w5:t1`). All 4 implementation/verification agents are already live and `interactive_ready` in the **`teams`** tab (**`w5:t2`**) in a 2×2 grid:

| Pane | Agent Name | Grid Pos | Model | Effort | Exclusive Ownership |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `w5:p1` | **Lead (You)** | Tab `w5:t1` | *(Current session)* | High | Git init, root `Cargo.toml`, `rly-core` shared contract (`types.rs`, `error.rs`, `traits.rs`), `.relay/teams/`, integration, reviews, final `cargo test` |
| `w5:p2` | **`vcs-core`** | Top-Left | `gemini-4-neon-xhigh` | `xhigh` | `crates/rly-core/src/{store.rs, git.rs, config.rs, workspace/*.rs}` |
| `w5:p3` | **`gate-semantic`** | Top-Right | `gemini-4-neon-high` | `high` | `crates/rly-gate/src/*.rs` |
| `w5:p4` | **`cli-tui`** | Bottom-Left | `claude-sonnet-5-5-medium` | `medium` | `crates/rly-cli/src/*.rs` |
| `w5:p5` | **`qa-verifier`** | Bottom-Right | `gemini-4-hydrogen-high` | `high` | `tests/**` (integration test suite & Windows fixture builder) |

### Non-Negotiable Constraints
1. **No Opus models:** Do not start or switch any agent to Opus (`claude-opus-*` quota is low).
2. **No Antigravity `/teamwork` subagents or extra `coordinator` pane:** You are the Lead; delegate exclusively to the 4 live Herdr agents in `w5:t2` via `herdr agent prompt`.
3. **Zero file-overlap rule:** Only Lead edits root `Cargo.toml`, `Cargo.lock`, and shared contract files (`types.rs`, `error.rs`, `traits.rs`). If a worker needs a new dependency, it asks Lead to add it.
4. **Do not touch `w1` (`myelin`)** or close tabs/panes you did not create. Always follow `C:\Users\obaid\Downloads\SKILL.md` when controlling Herdr.
5. **Cross-platform from Day 1:** Primary runtime & E2E verification on Windows, with macOS (`#[cfg(target_os = "macos")]`) and Linux (`#[cfg(target_os = "linux")]`) `WorkspaceDriver` implementations guarded cleanly and tested via cross-platform abstraction unit tests.

---

## 2. Stage 0 — Lead Contract Lock (Lead Only, Before Dispatching)

Execute completely in `w5:p1` before prompting any worker:

1. **Git Bootstrap:**
   - Run `git init` in `C:\Users\obaid\Documents\Projects\relay` (default branch `main`).
   - Add `.gitignore` (ignoring `/target/`, `.relay/workspaces/`, `.relay/shadow/`, `.relay/indexes/`, `.relay/relay.db*`, `.relay/daemon.json`, while keeping `.relay/teams/*.toml` tracked).
   - Commit `Relay-idea.md`, `PLAN-WAVE1.md`, and `.gitignore` as the clean base commit (exclude `HANDOFF-LEAD.md` or ignore it if temporary).
2. **Workspace `Cargo.toml` (Slice 1 Crates Only):**
   - Members: `crates/rly-core`, `crates/rly-gate`, `crates/rly-cli`.
   - Pin workspace dependencies:
     - `rusqlite` (`features = ["bundled"]` so SQLite builds self-contained on Windows/macOS/Linux with zero external DLL issues)
     - `serde`, `serde_json`, `toml`, `thiserror`, `ulid`, `chrono`, `clap` (`features = ["derive"]`), `tempfile` (dev-dep)
     - `windows-sys` under `[target.'cfg(windows)'.dependencies]` (only features needed for ReFS clone / Junctions / extended paths)
3. **Lock Shared Core Contract in `rly-core`:**
   - `types.rs`: `StateNode`, `AgentRole`, `ComputeProfile`, `EffortLevel`, `VerificationState`, `VerificationReport`, `ConflictDetail`, `HandoffBrief`, `AgentMessage`, `SymbolRef`, `WorkspaceRecord`, `RelayConfig`, `TeamBlueprint`.
   - `error.rs`: Unified `RlyError` (`thiserror`) and `Result<T>`.
   - `traits.rs` (or public API signatures): `StateStore`, `GitPlumbing`, `WorkspaceDriver`, `ShadowGate`, `PromoteCompiler`.
   - Compiling stub modules for `store.rs`, `git.rs`, `config.rs`, `workspace/{mod,windows,macos,linux,fallback}.rs`, `crates/rly-gate/src/lib.rs`, and `crates/rly-cli/src/main.rs`.
4. **Team Blueprint Config (`.relay/teams/relay-wave1.toml`):**
   - Capture the Wave 1 roster (`vcs-core`, `gate-semantic`, `cli-tui`, `qa-verifier` + Lead) and Slice 2 placeholders (`runtime-adapters`, `daemon-mcp`), using zero Opus models.
5. **Baseline Gate:**
   - Run `cargo check --workspace` until 100% green, then commit as `"feat: lock Slice 1 workspace and core contract"`.

---

## 3. Stage 1 — Parallel Build Wave (Dispatch via `herdr agent prompt`)

Dispatch scoped, self-contained briefs to all 4 live agents in `w5:t2` simultaneously. Remind every worker:
- Edit **only** your assigned files.
- Never edit root `Cargo.toml` (ask Lead if a crate is needed).
- Run `cargo check -p <crate>` (or unit tests in your crate) before reporting done.

### 3.1 `vcs-core` (`w5:p2`)
- **Files:** `crates/rly-core/src/{store.rs, git.rs, config.rs, workspace/*.rs}`
- **Deliverables:**
  1. **SQLite WAL Store (`store.rs`):** Initialize `.relay/relay.db` in WAL mode with foreign keys enabled; tables for `state_nodes`, `workspaces`, `handoff_briefs`, `bus_messages`, `semantic_leases`, `verification_runs`. Full CRUD + DAG traversal queries (list nodes, get ready queue, update verification status).
  2. **Git Plumbing (`git.rs`):**
     - Manage hidden refs `refs/relay/nodes/<state_id>` and `refs/relay/shadow/main`.
     - Private `GIT_INDEX_FILE` (`.relay/indexes/<ws_id>`) + `GIT_WORK_TREE` with `-c core.longpaths=true` on Windows.
     - `checkpoint_tree` (`git add -A` + `git write-tree` + pin ref).
     - `rewind_tree` (`git read-tree --reset -u <tree_sha>` without disturbing ignored caches).
     - `merge_trees_in_memory` (`git merge-tree --write-tree --merge-base=<base> <ours> <theirs>`) returning either merged tree SHA or structured `ConflictDetail`s.
     - Ensure canonical `git status`, `git branch`, and `git log` remain 100% untouched.
  3. **Config Loader (`config.rs`):** Load/write `relay.toml` (verification command, `max_parallel_verifiers`, `copy_ignored`, dependency link paths, port offset base) and `.relay/teams/*.toml`.
  4. **Cross-Platform `WorkspaceDriver` (`workspace/*.rs`):**
     - Windows (`windows.rs`): ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` block-clone probe with automatic NTFS parallel-copy fallback; `core.longpaths=true` + extended-path (`\\?\`) safe handling; **non-Admin NTFS Directory Junctions** for opt-in dependency links.
     - macOS (`macos.rs`, `#[cfg(target_os = "macos")]`): APFS `clonefile` + symlink dependency linking.
     - Linux (`linux.rs`, `#[cfg(target_os = "linux")]`): Btrfs/XFS `FICLONE` + fallback copy + symlink dependency linking.
     - Shared (`mod.rs` / `fallback.rs`): Tracked-file materialization, `copy_ignored` (e.g., `.env`), deterministic `RLY_WORKSPACE_ID` and `RLY_PORT_OFFSET` generation, plus cross-platform abstraction unit tests.

### 3.2 `gate-semantic` (`w5:p3`)
- **Files:** `crates/rly-gate/src/*.rs`
- **Deliverables:**
  1. **Persistent Shadow Workspace Manager:** Initialize/maintain `.relay/shadow/` anchored at `refs/relay/shadow/main` so incremental build caches stay warm.
  2. **Sequential Speculative Shadow Merge Queue (`max_parallel_verifiers = 1`):**
     - Dequeue `READY` `StateNode`s in deterministic order.
     - Compute in-memory 3-way merge (`git merge-tree`) against current `shadow-main`.
     - On textual conflict: mark node `CONFLICT` with conflicting file/hunk details; do **not** advance `shadow-main`; continue processing remaining candidates.
     - On clean merge: materialize merged tree into `.relay/shadow/`, run configured `relay.toml` verification command, capture exit code + stdout/stderr.
     - On verification pass: advance `refs/relay/shadow/main` to the merged tree and mark node `VERIFIED_INTEGRATED`.
     - On verification failure: mark **only** that candidate `FAILED` with unambiguous blame attribution + exact diagnostics; leave `shadow-main` untouched at last green state; continue processing subsequent candidates against last green `shadow-main`.
  3. **Git Projection Compiler (`promote`):**
     - Compile `VERIFIED_INTEGRATED` state(s) into clean Git commit(s) via `git commit-tree` + `git update-ref` on the target branch.
     - Attach all 5 provenance trailers: `Agent-Id:`, `Agent-Cli:`, `Team-Blueprint:`, `Verified-By:`, `Relay-State:`.

### 3.3 `cli-tui` (`w5:p4`)
- **Files:** `crates/rly-cli/src/*.rs`
- **Deliverables:**
  - Clean `clap` v4 CLI driving `rly-core` and `rly-gate`:
    - `rly init`
    - `rly ws create <name> [--agent ...] [--cli ...]` / `rly ws list` / `rly ws env <name>`
    - `rly checkpoint <ws> -m "<summary>" [--ready] [--agent ...] [--cli ...]`
    - `rly rewind <ws> <state_id>`
    - `rly fork <ws> <new_name>`
    - `rly gate run` / `rly gate status`
    - `rly log [--json]`
    - `rly promote [--branch <name>] [--team <name>] [--message <msg>]`
  - Clean human-readable terminal formatting plus `--json` output on inspection/state commands.

### 3.4 `qa-verifier` (`w5:p5`)
- **Files:** `tests/**` (workspace integration test crate or `crates/rly-cli/tests/` + `crates/rly-gate/tests/`)
- **Deliverables:**
  1. **Canonical Git Purity Test:** Run `init`, `ws create`, `checkpoint`, `rewind`, `fork`, `log` and assert `git status`, `git branch`, and `git log` on the canonical repo are completely unchanged prior to `promote`.
  2. **Windows Guarantees Suite:**
     - Long paths (`>260` characters) handled cleanly.
     - `copy_ignored` copies `.env` into workspaces without polluting Git.
     - Deterministic `RLY_WORKSPACE_ID` and distinct `RLY_PORT_OFFSET` per workspace.
     - Non-Admin NTFS Directory Junction creation & verification on Windows.
  3. **Cross-Platform Driver Abstraction Tests:** Verify driver selection, policy guards, and path normalization logic.
  4. **Slice 1 Exit Criteria E2E Test (Windows):**
     - Create a real fixture project (e.g., tiny fast-compiling Rust or Node/TS fixture) with `relay.toml` verification configured.
     - Spin up **2 parallel workspaces** (`ws-broken` and `ws-good`).
     - In `ws-broken`, introduce a **cross-file signature break** (compiles nowhere / fails verification) and checkpoint `--ready`.
     - In `ws-good`, make a valid passing change and checkpoint `--ready`.
     - Run Shadow Gate (`max_parallel_verifiers = 1`).
     - Assert:
       - `ws-broken` is quarantined as `FAILED` with unambiguous blame and real compiler diagnostics.
       - `ws-good` passes as `VERIFIED_INTEGRATED` and advances `refs/relay/shadow/main`.
       - `rly promote` creates a clean Git commit on the canonical branch containing `ws-good`'s changes (and none of `ws-broken`'s) with all 5 trailers (`Agent-Id:`, `Agent-Cli:`, `Team-Blueprint:`, `Verified-By:`, `Relay-State:`).

---

## 4. Stage 2 — Lead Integration, Review & Fix Loop

1. Monitor agents via `herdr agent list`, `herdr agent wait <name>`, and `herdr agent read <name> --source recent-unwrapped --lines 120`.
2. Review every worker's diff (`git status`, `git diff`) for contract adherence, Windows path/quoting bugs, and error handling.
3. Run full workspace checks:
   - `cargo check --workspace`
   - `cargo clippy --workspace --all-targets`
   - `cargo test --workspace`
4. Route any failures back to the owning worker (`vcs-core`, `gate-semantic`, `cli-tui`, or `qa-verifier`) via `herdr agent prompt` until every check and Slice 1 exit criterion passes cleanly.

---

## 5. Stage 3 — Slice 1 Sign-Off

- Run a live CLI smoke test with the built `target\debug\rly.exe`.
- Commit the verified Slice 1 milestone to Git.
- Report verified results to the user and await approval before starting **Wave 2 (Slice 2: `rly-daemon`, `rly-runtime`, `rly-mcp`, `rly-bus`)**.
