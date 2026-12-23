# Relay (`rly`) — Wave 4 (Hardening Pass) Lead Execution Plan

**Repository:** `C:\Users\obaid\Documents\Projects\relay`
**Spec:** `Relay-idea.md` (Sections 4.1, 5, 6.2, 8.2) — this wave hardens Slices 2–3; it adds no new slice. Slice 4 (TUI/web) is the next wave.
**Baseline:** `adc8c66` (Slice 3 complete: 211 tests, 0 clippy warnings). After the Stage 0 contract lock: **214 tests**.

---

## 1. Team (Herdr workspace `w5`, tab `w5:t3`)

Lead runs in `w5:p1`. Never touch workspace `w1` (`myelin`).

| Pane | Agent | Vendor | Model | Effort | Exclusive Wave 4 ownership |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `w5:p1` | **Lead** | `claude` | Fable 5.2 | — | `PLAN-WAVE4.md`, all `Cargo.toml`, `Cargo.lock`, `crates/rly-core/**`, review, integration, commit |
| `w5:p6` | **`vcs-core`** | `agy` | `gemini-4-neon-xhigh` | `xhigh` | `crates/rly-gate/src/**` |
| `w5:p7` | **`gate-semantic`** | `claude` | `claude-opus-5-6` | `xhigh` | `crates/rly-daemon/src/**` |
| `w5:p8` | **`cli-tui`** | `claude` | `claude-opus-5-6` | `high` | `crates/rly-runtime/src/**`, `crates/rly-mcp/src/**`, `crates/rly-cli/src/**` |
| `w5:p9` | **`qa-verifier`** | `agy` | `gemini-4-neon-high` | `high` | `crates/rly-cli/tests/**`, `scripts/**` (new) |

### Rules for every agent
1. **Zero file overlap.** Edit only what you own. Never edit any `Cargo.toml`, `Cargo.lock` or `crates/rly-core/**`; if you need a contract or dependency change, say exactly what in your report.
2. **Never commit, stash or switch branches.** The Lead commits.
3. **All 214 tests stay green, 0 clippy warnings** (`cargo clippy --workspace --all-targets --offline -- -D warnings`).
4. **Shared checkout and `target/`:** three other agents build at the same time. Use `--offline`, scope cargo to your crate (`-p <crate>`), expect build-lock waits, and retry if another crate is briefly broken. Never fix files you do not own — report them.
5. **Flakiness counts as failure.** Loop any test that touches the daemon, the watcher or processes (at least 10 runs) before calling it green. Fix root causes; do not lengthen timeouts to hide a race.
6. **Real CLIs:** `claude` and `agy` are installed. Live checks must use cheap models (`gemini-4-neon-low`, a small Claude model), must stop every daemon and agent they start, and must not touch the other interactive agent sessions on this machine. Copy `rly.exe`/`rlyd.exe` out of `target\debug` before running them live, so builds are not blocked by a locked binary.
7. **Memory is tight (16 GB shared with another project).** Do not run several heavy loops in parallel.
8. **Report as a file.** When done, write your report as Markdown to `C:\Users\obaid\AppData\Local\Temp\claude\s\944318638555\scratchpad\wave4\<your-name>-report.md` (create the folder) and reply only with that path. Report: files changed, public API added, test counts, loop evidence, clippy result, what you could not verify, contract requests.

---

## 2. Stage 0 — Lead Contract Lock (done before dispatch)

- **`TokenUsage` (`rly-core/src/runtime.rs`)** now carries two kinds of data:
  - billing counters (`input_tokens`, `output_tokens`, `cache_*`, `cost_usd`) are **deltas** that `accumulate` sums;
  - new `context_used: u64` is a **gauge**: tokens occupying the context window as of the most recent model call; latest non-zero value wins, `0` = not reported.
  - `context_tokens()` returns the gauge when present and falls back to the billing sum otherwise; `billed_tokens()` is the sum; `TokenUsage::single_call_context(input, cache_read, cache_write, output)` builds a gauge value.
  - `context_window == 0` now means "the CLI did not report a window".
- **`RelayConfig.telemetry: TelemetryConfig`** (`[telemetry]` in `relay.toml`): `default_context_window`, `context_windows` (model id or prefix → tokens) and `resolve_context_window(model, reported)`.
- **Durable daemon state (SQLite schema v4):** table `daemon_state(namespace, key, value_json, updated_at_ms)` and `StateStore::{put_daemon_state, get_daemon_state, list_daemon_state, delete_daemon_state}` (default no-op impls for test doubles), with namespaces `DAEMON_NS_SELF_HEAL`, `DAEMON_NS_OPEN_PROMPTS`, `DAEMON_NS_RELEASED_FILES`.
- Gate: clippy 0 warnings, 214 tests green → commit `feat: lock Wave 4 telemetry and durable daemon-state contracts`.

---

## 3. Stage 1 — Parallel Work

### 3.1 `gate-semantic` — `crates/rly-daemon/src/**`
1. **Context telemetry (highest priority).** Today `telemetry.rs` derives utilization from the accumulated billing sum, so a multi-call turn counts its context several times, and it assumes a 200,000-token window for CLIs that report none. Change it so that:
   - utilization = `usage.context_tokens()` (the gauge) ÷ the window from `config.telemetry.resolve_context_window(agent model, reported window)`; a reported window of `0` is "unknown", not zero capacity;
   - billing totals and cost keep accumulating as before;
   - `warn_at` / `compact_at` decisions use the new utilization; a handoff must never fire in the middle of a turn because of a mid-turn `Usage` event that only moved billing counters;
   - after a handoff/respawn the gauge resets for the new process;
   - `POST /api/v1/agents/{id}/telemetry` follows the same rules (Slice 2 tests that post summed deltas without a gauge keep their current behaviour through the fallback).
   - Coordinate with `cli-tui`, who makes the adapters emit the gauge. Both sides must land together; write your tests against `StreamEvent`s built by hand.
2. **Persist self-heal state.** Write through to `daemon_state` on every change and load on start: `SelfHealStatus` per agent, open prompts, and explicit lease releases (so a released, still-modified file is not re-leased after a restart). After a restart: attempt counts continue, a finished turn of an agent with an open prompt is still auto-checkpointed, `Exhausted` stays exhausted, healed/removed entries are cleaned up.
3. **Leftover queue at start.** If ready checkpoints are already queued when `rlyd` starts and `gate.auto_run` is on, run the gate once after startup.
4. **Shutdown during verification.** Verify (and fix if needed) that `rly daemon stop` returns promptly while a verification command is running, that the verifier's process tree is reaped, and that the unfinished candidate stays queued for the next start.
5. **Pre-edit alert noise.** `POST /api/v1/hook/pre-edit` currently returns this agent's still-active `#ast-alerts` even when the file being edited has no collision. Return, in `alerts` and `injected_context`, only alerts whose `target_file` or leased file is the file being edited (plus real collisions); requests without a file keep today's behaviour.
6. **Tests** for each item, including restart tests that stop and restart a daemon on the same repo. Loop them.

### 3.2 `cli-tui` — `crates/rly-runtime/src/**`, `crates/rly-mcp/src/**`, `crates/rly-cli/src/**`
1. **Adapters emit the context gauge.** For Claude Code stream-json and `agy` 1.6.3 stream events, fill `TokenUsage.context_used` from the usage of the *latest single model call* (`TokenUsage::single_call_context`), keep billing counters as non-overlapping deltas (no double counting between per-call `Usage` events and the closing `TurnComplete.usage`), and set `context_window` to the reported value or `0` when the CLI reports none (do not substitute 200,000). Verify the real field names against live `claude` and `agy` output on cheap models, not from memory, and base parser tests on captured lines.
2. **Relay MCP tools for `agy`.** `agy` 1.6.3 has no per-session MCP flag and rejects unknown `--settings` keys, so `agy` agents have no Relay tools. Investigate a session-scoped route — an ephemeral plugin or MCP declaration under the runtime dir already passed with `--add-dir`, `agy mcp`/`agy plugin` docs and `--help` — and implement it if one exists **without writing to global user config**. Prove it live: a real `agy` agent spawned through `rlyd` calls `rly_bus_post` and the message appears on the bus. Also check whether `agy`'s sandbox lets the MCP bridge reach `127.0.0.1`. If no session-scoped route exists, do not fake it: document the limitation in code and in your report, with the evidence.
3. **`rly promote` through the daemon** when one is live (same pattern as `rly checkpoint` / `rly gate run`), falling back to the direct path otherwise. This needs a daemon route; agree the route name and DTO with the Lead (contract request) before `gate-semantic` adds the handler — report it early rather than at the end.
4. **Hooks under PowerShell.** On Windows without Git Bash, Claude Code runs hooks through PowerShell, where a quoted `rly` path may not execute. Make the generated hook command work under both `sh` and PowerShell (or choose the form from what is installed), and test with a repo path containing a space.
5. **Docs in help text.** `rly hook pre-edit --help` (or the README section if one exists in your paths) should state that in default warn mode the alert reaches the model with the edit result, and that `[semantic] block_on_collision = true` blocks before the edit.
6. **Tests** for each item; live evidence for 1, 2 and 4.

### 3.3 `qa-verifier` — `crates/rly-cli/tests/**`, `scripts/**`
1. **Regression suites (mock-based, always on):**
   - `wave4_telemetry.rs`: a turn with several model calls no longer inflates utilization; handoff fires at the right gauge value and not mid-turn; config-resolved windows; no gauge → legacy fallback; gauge resets after respawn. Make the Claude and `agy` mocks in `tests/common/mod.rs` emit realistic multi-call usage.
   - `wave4_restart.rs`: real `rlyd` stopped and restarted on the same repo mid-self-heal — attempts continue, the open prompt still leads to an auto-checkpoint, `Exhausted` survives, explicit lease releases survive, a queue left behind runs once at start, `daemon stop` during a slow verification returns promptly and leaves no orphan processes.
   - Hook alert scoping: an unrelated file gets no stale alert; the coupled file still does.
2. **Live two-agent exit-criteria run:** `scripts/live-two-agent.ps1` (opt-in, never part of `cargo test`): temp repo, real `rlyd`, one real `claude` worker and one real `agy` worker on cheap models editing coupled symbols; asserts soft-lease alerts reached both, a broken ready checkpoint is failed automatically, the diagnostic reaches the offending worker, and the queue goes green; then a second scenario driving one worker to `Exhausted` with the Lead escalation DM, and a self-heal turn that changes nothing. It must print a pass/fail line per assertion, stop everything it started in a `finally`, and leave the temp repo path in its output. Run it and include the transcript in your report. Anything the live run exposes becomes a mock-based regression test plus a bug report naming the owner.
3. **Unix check.** Find out whether WSL with a Rust toolchain is available on this machine (`wsl -l -v`, `wsl cargo --version`). If yes, run `cargo test --workspace --offline` there (separate target dir) and report results and failures by owner. If not, do not install anything: review the `cfg(unix)` paths touched in Slices 2–3 (hook command quoting, watcher, process groups) by reading, and list exactly what remains unverified.
4. Do not weaken assertions to make a test pass; report implementation bugs with owner and repro.

### 3.4 `vcs-core` — `crates/rly-gate/src/**`
Light load this wave; these are independent of the others.
1. **Gate run cancellation support.** `gate-semantic` needs a verification that is in flight to stop promptly on daemon shutdown. Check what `runner.rs` offers today (timeout handling, process-tree kill on Windows and Unix) and add a way to cancel a running verification from outside — for example a cancellation flag checked by the wait loop — that kills the whole process tree and leaves the candidate `Queued`. Keep the `ShadowGate` trait signature; expose the mechanism on `ShadowGateEngine` and tell `gate-semantic` the exact API in your report as early as possible (write an interim note to your report file once the API exists).
2. **Indexer hardening:** add tests (and fixes) for cases the Slice 3 suites do not cover: files with a UTF-8 BOM, CRLF-only files, very large files (must not blow up; agree with the daemon's 4 MiB skip), Rust `pub(crate)` vs `pub`, TS `export { a as b }` / `export * from`, re-exports through `index.ts`, Python relative imports with `..`, Go files with build tags and `_test.go`, and path resolution on case-insensitive filesystems.
3. **Unix path review:** read `indexer/resolve.rs` and `lease.rs` for assumptions that only hold on Windows (path separators, case folding) and fix or list them.

---

## 4. Stage 2 & Stage 3

1. Lead reads each report file, then the diff, and spot-checks claims before repeating them.
2. `cargo clippy --workspace --all-targets --offline -- -D warnings` and `cargo test --workspace --offline` green on **three consecutive runs**; daemon-touching suites looped.
3. Fix loops routed to the owning agent.
4. Live Windows smoke test with copied binaries, including a daemon restart mid-self-heal, plus the two-agent live script.
5. Commit the hardening milestone, rewrite `HANDOFF-LEAD.md` for Slice 4, and report — including everything left unverified.
