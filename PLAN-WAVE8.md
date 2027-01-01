# Relay (`rly`) — Wave 8 plan: every known limit, with its fix

Written by the temporary worker `fixer` (Fable 5.2) on 2026-12-25 and updated when it stopped.
Each row has a status (DONE, PARTLY, NOT DONE) and, where not done, the recommended fix:
files, change, test. `HANDOFF-LEAD.md` says what to do with it.


Every row says **DONE**, **PARTLY** or **NOT DONE**. For a row that is not done, "What to do"
is the fix I recommend, with files, the change and the test. Where I name a function I have
read it unless the row says "(not read)". The details of what was done, what ran and what was
never verified are in `.team/outbox/fixer.md`, one section per item.

Sizes: S under an hour, M one to three hours, L more.

## 1. Platform

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 1.2 | NOT DONE (needs a Mac) | Run `sh scripts/smoke.sh` and one `rly run --cli claude` there. No code. Also not run on macOS: every Unix change of this task (1.6 `setsid`, 6.24 `chmod`, 6.14 a hard links). | S |
| 1.3 | DONE | Test repositories set `core.autocrlf=false` themselves; suite passes with a global `autocrlf=true`; guard test `rly-gate tests::checkpoint_gate_and_promote_keep_line_endings_under_autocrlf`. Left for the lead: drop `.github/workflows/ci.yml` lines 37-38. | - |
| 1.4 | NOT DONE (needs a signed-in agent in WSL) | No code. | S |
| 1.6 | DONE | `setsid` for the daemon of `rly up`, log in `.relay/rlyd.log`. Test `rly-cli/tests/wave8_background_daemon.rs` (fails in WSL without the fix). | - |
| 1.7 | NOT DONE (needs real `agy` on Unix) | No code. | - |
| 1.8 | DONE | `SourceLanguage::from_path`, unit test. | - |
| 1.9 | DONE (checked, no code change) | Test `rly-gate tests::the_git_queries_of_the_gate_work_from_a_verbatim_repository_root` passes on the code as it was. | - |

## 2. Promote and the shadow base

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 2.4 | NOT DONE (design choice) | I recommend keeping one shadow base and saying clearly when a promoted branch is unmerged. The notes of 2.7/2.9/2.8 now do the "say" part (`GateStatus.shadow_base_notes`). Still to do under this choice: the promote refusal ("depends on work promoted to `X`", `rly-gate/src/promote.rs`) should name the `git merge X` that ends the loop; test in `rly-gate/src/tests.rs` next to `later_promote_to_checked_out_branch_neither_leaks_nor_forgets_release_work`. | S |
| 2.5 | NOT DONE (design choice) | `rly ws sync <ws> [--onto <branch>]`: three-way merge of (workspace base tree, target tree, workspace tree) with `GitPlumbing::merge_trees_in_memory`, written into the workspace with `rewind_tree`, base moved, new checkpoint. Recommend: refuse with uncheckpointed edits (compare `checkpoint_tree` with the head state's tree first), write conflict markers, never queue for the gate by itself. Test in `rly-cli/tests`: workspace behind `main`, sync, promote lands without the "depends on" refusal. | L |
| 2.6 | DONE | `promote::is_verified_tree` compares the command. Test `a_green_run_of_another_command_does_not_verify_a_tree`. | - |
| 2.7 | DONE (as "say so") | Notes in gate status and on `#gate-events`. Tracking promoted trees so that a rebased branch still counts: NOT DONE, needs 2.4. | - |
| 2.8 | DONE | Patch-id check (`git cherry`) before a promoted branch is merged over the checked-out one. Test `promoted_work_that_was_squash_merged_and_reverted_does_not_come_back`. Not covered: a squash the user edited before committing; a partial cherry-pick. | - |
| 2.9 | DONE | With 2.7, names the files. | - |
| 2.10 | NOT DONE (needs 2.4 / 2.5) | - | - |
| 2.11 | NOT DONE | `rly-gate/src/reverify.rs` (read in part): a refused promote leaves one request; keep requests as a map by (target branch, workspace), serve each once per `run_queue`, drop one whose plan no longer exists (its states were promoted or rewound). Add `rly gate run --forget-reverify` (`rly-cli/src/cli.rs`, `commands.rs`) that clears the map. Test in `rly-gate/src/tests.rs` with `RealRepo`: two refused promotes to two branches (`repo.promote(None, "a")`, `repo.promote(None, "b")`), one `engine.run_queue()`, both promotes then land. | M |
| 2.12 | NOT DONE | `VerificationReport` (`rly-core/src/types.rs`) gets `reverify_target: Option<String>` with `#[serde(default)]`; `reverify.rs` sets it; `GateStatus` gets `reverifications: Vec<...>` (last one per target) filled in `rly-gate/src/lib.rs` `status()`; `format_gate_status` (`rly-cli/src/format.rs`) prints the section, and `rly-cli/src/tui/fixture.rs`, `rly-daemon/src/wave5_tests.rs` need the new field (as `shadow_base_notes` did). Test: extend `format_gate_status_includes_all_buckets`, and a `RealRepo` test that a failed re-verification shows under its target. | M |
| 2.13 | DONE (checked, no code change) | Test `a_store_without_a_recorded_shadow_base_still_sees_that_the_branch_moved`; fails with the fallback removed. | - |
| 2.14 | DONE | Overlay commit reused. Test `an_idle_sync_keeps_the_commit_of_the_sync_before_it`. | - |
| 2.15 | NOT DONE | Move the queries of `rly-gate/src/ancestry.rs` (`is_ancestor`, `commit_tree_sha`, `merge_commits`, `merge_conflict_files`, `merge_base`, `same_changes`, `ignores_case`, `checked_out_elsewhere`) behind `GitPlumbing` as default methods in `rly-core/src/traits.rs` that run Git in `repo_root()`, so `MockGitPlumbing` (`rly-gate/src/tests.rs:~585`) can override them. Pure refactor; the proof is one mock-based test of `desired_idle_shadow_tree` that needs no real repository. Do it late: it touches every caller in `lib.rs` and `promote.rs`. | M |
| 2.17 | NOT DONE | New `GitPlumbing::changed_entries(old_tree, new_tree)` = `git diff-tree -r -z --raw` (path, old mode, new mode, ids). `promote.rs` `config_changes` (line ~316) uses it instead of names only: (1) a mode-only change of `relay.toml` counts; (2) when `relay.toml`, `.relay` or `.relay/teams` is a link (mode 120000) in either tree, a change under the link's target counts too. (3) In the promote commit message, body lines that start with one of Relay's trailer keys (`Relay-State:`, `Verified-By:` and the three others built in `promote.rs`) are indented so they cannot pass for trailers. Three tests in `rly-gate/src/tests.rs`, one per point; the existing `wave6_promote_config` tests in `rly-cli/tests` must still pass. | M |
| 2.18 | NOT DONE | Where `promote.rs` returns `CheckoutNotSynced`, store (branch, old tree, new tree) under a meta key; new command `rly sync` (`rly-cli`) calls `GitPlumbing::sync_head_worktree_from` again and clears the key; the next promote tries it first. Test in `rly-cli/tests`: make the checkout fail once (a file open exclusively on Windows, a read-only folder on Unix), promote, release, `rly sync`, `git status` clean. | M |

## 3. Verification runs

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 3.1 | DONE on Windows; Unix NOT DONE (not worth it yet) | `runner.rs` starts the unconfined shell suspended, then job, then resume. Test `what_the_shell_starts_before_it_is_in_the_job_ends_with_the_run`. Found: with the default `sandbox = "auto"` the limit never applied on Windows. Unix `setsid` escape: a cgroup or `PR_SET_CHILD_SUBREAPER` per run; do it together with a Linux sandbox (6.1 d). | - |
| 3.2 | NOT DONE | Docs in code: in the `relay.toml` template (`rly-core/src/config.rs`, the default text written by `rly init`), next to `timeout_secs`, say that reaping and draining output come after the timeout, so a run can take a few seconds longer. Test: the template contains the sentence. | S |
| 3.3 | NOT DONE | Same template, next to `command`, and the `rly init --help` text in `rly-cli/src/cli.rs`. Test as 3.2. | S |
| 3.4 | NOT DONE | `scripts/smoke.ps1` and `scripts/smoke.sh`: a step whose verification command leaves a child behind (`ping -n 60` / `sleep 60 &`), run through `rlyd`, then check the child is gone; and `rly daemon stop` while such a run is in flight. Both scripts start `rlyd`: they must stop it in the same run. | M |

## 4. Daemon state

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 4.3 | PARTLY | Renamed to `TokenUsage::reported_context_tokens` / `reported_utilization`. **No test**, so by the brief's rule the limit stays until the lead decides. A test would have to show a caller that confused billed tokens with the gauge; I found none. | - |
| 4.4 | NOT DONE | `rly-daemon/src/leases.rs` (not read in full): keep a set of (holder lease id, warned agent) in `DaemonState`; `handle_pre_edit_hook` (`bus.rs`) records an alert only when the pair is new, and the pair is dropped when the lease is released or changes. Test in a daemon test file with the `Fixture`: two edits of the same file by one agent against one lease give one `#ast-alerts` message. Behaviour change. | M |
| 4.5 | NOT DONE | `rly-daemon/src/bus.rs` `handle_pre_edit_hook`: of recent `#ast-alerts` (max `MAX_RECENT_AST_ALERTS` = 20), show one that was not written by `SOFT_LEASE_AGENT` only for 30 minutes after it was posted, or when its body names the file being edited. Test next to `no_message_looks_like_another_one_to_the_agents` (`wave6_tests.rs`). Behaviour change. | S |

## 5. Telemetry

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 5.1, 5.2 | NOT DONE (needs the real numbers) | One table in `TelemetryConfig::context_window_for` (`rly-core/src/types.rs`). I did not guess a window: a wrong one is the bug. | S |
| 5.3 | NOT DONE (needs a real run) | Read from real CLI output whether subagent usage is reported. | ? |
| 5.4 | NOT DONE | `AgentTelemetry` (`rly-core`) gets `auto_handoff_off: bool` with `#[serde(default)]`; set it in `rly-daemon/src/telemetry.rs` where the daemon stops handing an agent off by itself (near line 742, where it posts the notice to the Lead); show it in `format_daemon_status` (`rly-cli/src/format.rs`) and in the TUI agent line (`rly-cli/src/tui/view.rs`). Test: the telemetry test that reaches the notice (`wave4_tests.rs:489` checks the notices) also checks the flag, and a format test. | M |

## 6. Agents, permissions, hooks

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 6.1 | NOT DONE ((a) needs real `agy`, (d) a design choice) | (a) `rly verify`: a command that runs the verification command through `rly-gate`'s sandbox in the workspace; give `agy` the exception for that in place of the raw command (`rly-runtime/src/adapters/agy.rs` `unsandboxed_commands`). Worthless unchecked against a real `agy`. (d) Linux: `bwrap` when installed, else Landlock; macOS: `sandbox-exec`. I recommend `bwrap` first. | L |
| 6.2 | NOT DONE (needs `agy` quota) | Rerun the `ask`-rule test. | S |
| 6.3 | PARTLY | DONE: `[agents.agy] confine` and `sandbox_exempt` in `relay.toml`. NOT DONE: a live run with a real `agy` of either setting. | - |
| 6.4 | NOT DONE | `rly-runtime/src/adapters/ephemeral.rs`, in `materialize_ephemeral_configs` before `protect_config_paths`: walk the workspace (no following of links, skip what Git ignores) for `GUARDED_FOLDERS` names and `.mcp.json` **below the top level** that the workspace's base tree does not have (`GitPlumbing::list_tracked_files` of the head state's tree: the caller, `rly-daemon/src/state.rs` `start_agent_now`, has the workspace record, so pass the list in through `SpawnConfig` or do the sweep in the daemon); move each to `.relay/quarantine/<agent>/<path>` and post one line on the agent's direct channel and `#gate-events`. Extra names from `relay.toml` (`[agents] guard = [...]`, next to `AgentsConfig` in `rly-core/src/types.rs`). Test in `ephemeral.rs` tests: a planted `sub/.claude/skills/x` is gone from the workspace and in quarantine after a spawn; a tracked `sub/.claude` stays. Behaviour change. | M |
| 6.5 | NOT DONE (needs `agy`) | README line "use block mode with `agy`" is a REQUEST. | - |
| 6.6 | NOT DONE (docs, REQUEST) | One README paragraph. | S |
| 6.7 | NOT DONE (needs a machine without Git Bash) | - | - |
| 6.8 | NOT DONE (user decision) | Recommend: keep inheriting, add `[agents] isolated_settings = true` later. | M |
| 6.9 | NOT DONE (not worth it) | A check per `agy` upgrade, not code. | - |
| 6.10 | NOT DONE (docs, REQUEST) | One line. | S |
| 6.11 | PARTLY | DONE: (c) pins wait for the operator unless an unconfined Lead sends them; (d) the client sends no token to another machine; (e) `[team] max_agents`. NOT DONE: (a), (b) need another OS user or a container for unconfined agents (design, L). Left of (d): a false daemon on 127.0.0.1; fix: `rlyd` writes a secret into the operator file, answers `/health` with a proof of it, `rly-mcp/src/client.rs` checks it before sending a token. | - |
| 6.13 | NOT DONE (not worth it) | Intended. | - |
| 6.14 | PARTLY | DONE: (a) hard links to outside left out of a checkpoint; (c) what a checkpoint leaves out is said; (d) dependency links made again after a rewind. NOT DONE: (b) not worth it (needs a file system that snapshots); (e) submodules in the shadow workspace need a design; (f) needs Developer Mode on Windows; (g) not read. | - |
| 6.15 | PARTLY | DONE: (a), (b), (c), (e), (h). NOT DONE: (i) needs the `unicode-normalization` dependency (REQUEST), then normalise names to NFC where `rly-daemon/src/state.rs` `running_in_another_case` compares them; (d), (g) need `agy`; (f) check in WSL whether an ended terminal agent that was not collected still counts as running (`is_agent_running`). The shared token still reads `GET /status`. | - |
| 6.17 | DONE | `rly_core::workspace_in_folder`. Test `a_name_that_means_the_folder_of_another_workspace_is_taken_without_a_daemon`. | - |
| 6.18 | PARTLY | DONE: a second `rlyd` on one repository does not start. NOT DONE: two daemons started in the same instant (hold an exclusive lock file between check and write in `rly-daemon/src/lock.rs`); console close on Windows (needs `Win32_System_Console`, REQUEST). | - |
| 6.19 | NOT DONE (not worth it) | Documented, intended. | - |
| 6.20 | NOT DONE | (not read in full) Blueprint mode into daemon state (`put_daemon_state`), so it survives a restart; drop `cli_binary_override` when a handoff changes the CLI (`rly-daemon/src/state.rs` `execute_handoff_now`, the `Respawn` struct); find out why effort changed in the Wave 6 live run. Test: restart test in `rly-cli/tests/wave5_restart.rs` style for the mode; a daemon unit test for the override. | M |
| 6.21 | NOT DONE | Buildable here: label `.relay/daemon.json` (as `sandbox.rs` labels `hidden_files`) when `rlyd` writes it, not only at a gate run; a fixture project with a build script in `rly-gate/src/sandbox_tests.rs`. Needs more than this machine: other ecosystems on real projects, old Windows, elevated `rlyd`. | M |
| 6.22 | DONE (not as planned) | A run goes on past a state it cannot run and reports it (`GateRunOutcome.not_run`); the state is **not** turned into a failed verdict, on purpose. `rly up` keeps a log. | - |
| 6.23 | DONE | No hook from the promoted tree at the checkout step. | - |
| 6.24 | DONE | `rly_core::restrict_to_owner`. | - |

## 7. Verification gaps

| # | Status | What to do |
|---|---|---|
| 7.1, 7.2, 7.3 | NOT DONE (needs real agents) | Script changes that cannot be run without tokens and `agy` quota. |
| 7.4 | NOT DONE (not worth it) | Noted only. |
| 7.5 | NOT DONE | Loop the test that KNOWN-LIMITS 7.5 names 50 times in WSL, one cargo command at a time; if it does not fail, leave it: the body of the error is printed now. Not started. |

## 8, 9. Notes and operator surfaces

| # | Status | What was done, or what to do | Size |
|---|---|---|---|
| 8.1 | DONE | `normalize_rel_path` in `rly-core`. | - |
| 8.2 | DONE | `ambiguous_state_node` lists the ids. | - |
| 9.2 | NOT DONE (needs Tailscale and a decision) | - | - |
| 9.3 | NOT DONE (not worth it) | Documented. | - |
| 9.4, 9.9 | NOT DONE (needs a person) | The page was not opened in a browser (see open items). | - |
| 9.5 | NOT DONE | `rly-daemon/src/dashboard.rs`: add recent alerts (`store` alerts list) and recent bus activity to the dashboard snapshot; show them in `crates/rly-daemon/ui/index.html`. Test: the dashboard snapshot test in the daemon. | M |
| 9.6 | NOT DONE | `DaemonEvent::GateRunFailed { error, state_ids }` (`rly-core/src/api.rs`), broadcast from `selfheal::gate_run_failed`; the TUI (`rly-cli/src/tui/net.rs`, `model.rs`) and the page take it. Test: a daemon test that subscribes to the event stream (`wave6_tests.rs` has `connect` for that) and sees the event after a run that errors; `no_token_is_in_an_answer_or_in_an_event` may need the new event too (not read). | S |
| 9.7 | NOT DONE (not worth it) | A limit of crossterm on Windows. | - |
| 9.8 | NOT DONE | TUI `h` / `e` (`rly-cli/src/tui/model.rs`): after the request, poll the approval or the agent until the outcome is known and show it. Test with `tui/fixture.rs`. | M |

## Open items

| Item | Status | What to do |
|---|---|---|
| `wave6_token_scopes` flake | NOT DONE | Did not fail in three full runs of the file today (14 passed each). `crates/rly-cli/tests/wave6_token_scopes.rs:1128`: replace the bare `expect` on `send()` by a panic that prints the whole source chain of the `reqwest::Error` (`std::error::Error::source` in a loop), `is_connect()` / `is_timeout()`, and whether a TCP connect to the daemon's port succeeds at that moment. Then loop the file 50 times. A guess to test, not checked: a pooled keep-alive connection the server has closed; `reqwest::Client::builder().pool_max_idle_per_host(0)` in the test client would rule it in or out. |
| Gate error line in the page | NOT DONE | Start `rlyd` on a scratch repository with a verification command whose tree is missing (as `wave8_tests::a_state_that_cannot_be_run_holds_up_no_other_workspace` builds one), open the page from `rly up`'s URL in a browser, look at the gate error line, stop `rlyd`. |
| 5-minute retry never seen firing | NOT DONE | `rly-daemon/src/selfheal.rs`: `AUTO_RUN_RETRY_DELAY` and `AUTO_RUN_SLOW_RETRY_DELAY` are constants; make them two `Duration` fields that the gate worker reads from `DaemonState` (set from `DaemonConfig`, defaults unchanged), set both to some milliseconds in one test, and assert through `gate_status().run_error.attempts` that a second and a third run happen. |
| `core.autocrlf` | DONE | 1.3. |
| Junction tests on Linux | NOT DONE | `#[cfg(unix)]` tests in `rly-core/src/git.rs` beside `checkpoint_leaves_junctions_out_and_rewind_does_not_reach_through_them`: a symbolic link to a folder outside the workspace, at the top and in the place of a tracked folder: the checkpoint stores the link as a link (mode 120000), not what is behind it; a rewind writes and deletes nothing behind it. Run in WSL. The new hard-link test does run on Linux (passed). |
| Review notes | PARTLY | DONE: host check (6.11 d), name hashes (6.15 h). NOT DONE: the three comments at `rly-gate/src/sandbox_tests.rs:418`, `:471` and `rly-core/src/git.rs:881` (line numbers of commit 001b2fb). |

## Review and second pass (2026-12-31)

`gate-semantic` reviewed the whole uncommitted tree (`.team/outbox/gate-semantic.md`): one
blocker and ten "should" findings. Fixed the same day, each with a test that was seen failing
on the code before the fix:

| Finding | Fix | Test |
|---|---|---|
| B1: the `[checkpoint]` note passed for the self-heal message, so a rejected checkpoint that left something out got no diagnostics | the note carries no state id | `wave8_tests::a_rejected_checkpoint_that_left_something_out_has_both_messages` |
| S1: states waiting behind a broken one counted towards giving up (6.22) | only states the gate tried count | `rly-gate tests::behind_a_state_that_cannot_be_run_only_its_own_workspace_waits` (with `A3`) |
| S2: a state that cannot be run blocked every re-verification (6.22 with 2.6) | re-verify also with `not_run` entries | `rly-gate tests::a_refused_promote_is_re_verified_beside_a_state_that_cannot_be_run` |
| S3: 6.23 was not closed: `update-ref` and `status` still ran a `reference-transaction` / `post-index-change` hook out of a promoted tree | every Git command on the repository runs without hooks (`GitCliPlumbing::run_repo_raw`) | `rly-core git::tests::the_checkout_after_a_promote_runs_no_hook_out_of_the_promoted_tree` (extended) |
| S4: the operator approved a pin of which only 400 characters were shown | a pin that waits has at most 400 characters | `wave8_tests::a_pin_that_its_approval_would_not_show_in_full_is_refused` |
| S5: a rewind went around the fork rule of 6.15 a | an agent that is no Lead rewinds only to its own states or what its head builds on | `wave8_tests::an_agent_rewinds_only_to_states_that_its_workspace_builds_on` |
| S6: spawns at the same time passed `[team] max_agents` | agents being started count, under one lock | `wave8_tests::agents_that_are_being_started_count_towards_the_limit` |
| S10: the left-out note went to the workspace's agent, not the one that made the checkpoint | `req.agent_id` first | `wave8_tests::what_a_checkpoint_left_out_is_said_to_the_agent_that_made_it` |
| note on 6.15 e: a team of `rly up` did not ask for a name in another case | checked before the team starts | `wave8_tests::a_team_with_a_running_name_in_another_case_does_not_start` |

Not fixed, now in `KNOWN-LIMITS.md`: S7, S8, S9 (hard links: a name that is not UTF-8, a file
that cannot be opened, a tracked file recorded as deleted; row 6.14), S11 (`git cherry` can say
"already there" wrongly; row 2.8), and the review's notes (rows 2.6, 6.11, 6.15, 6.18, 6.22).

Live, 2026-12-31: `scripts\live-two-agent.ps1 -CheckoutCli agy` 21 of 21; a real `claude` and
a real `agy` worker each got the held pin and the refused direct channel as text and went on.
Found on the way: no `rly` command answers an approval (new row 9.10); `agy` with
`gemini-4-neon-low` at the default effort failed at once without a log line (new row 7.6).

### The Linux failure, and the second review (same day)

`qa-verifier`'s first Linux run failed one test, the one of `KNOWN-LIMITS.md` 7.5, and its
error body named the cause for the first time: `<index>.lock: File exists`. QA traced every Git
call in WSL: the checkpoint that a handoff makes in the runtime ran beside a checkpoint of the
daemon on the same private index. The fault is as old as the handoff (6 of 100 runs on
`001b2fb`); Wave 8's extra `git ls-files` in a checkpoint made it show more often (13 of 100).

| What | Fix | Test |
|---|---|---|
| Two operations on one private index at once (7.5) | one lock per index in `GitCliPlumbing` (`one_at_a_time`), shared by clones | `rly-core git::tests::checkpoints_of_one_workspace_at_the_same_time_wait_for_each_other`; the restart test 100 of 100 in WSL |
| Review 2, S1: with the lock both succeed, and the second dropped the first from the workspace's history | a new state takes its parent from the head as it is after the snapshot (daemon and runtime) | `wave8_tests::a_checkpoint_and_a_handoff_at_the_same_time_are_both_in_the_history` (0 of 20 before), `rly-runtime manager::tests::a_handoff_builds_on_the_state_recorded_during_its_snapshot` |
| Review 2, S2: a rewind wrote the head outside the checkpoint lock | `DaemonState::rewind` takes it | `wave8_tests::a_rewind_waits_for_a_checkpoint_that_is_being_recorded` |
| Review 2, S3: a workspace `w.lock` had the lock file of `w` as its index | such a name gets a hashed index name | `rly-core git::tests::a_workspace_named_like_a_lock_file_does_not_stop_the_checkpoints_of_another` (by construction; the fault was tried with plain Git) |

Open after this, all in `KNOWN-LIMITS.md`: one transaction for "read head, insert state, move
head" (`StateStore::append_state_node`, signature in `.team/outbox/gate-semantic.md`), the
order of head and links in a rewind, the CLI without a daemon (7.5); the name `shadow` and Git
work on async threads (6.25); filters, merge drivers and `include.path` (6.23).

## Result of the second half (2027-01-01)

Decisions of the user: Apache-2.0; the gate's sandbox stays on by default on Windows; one shadow
base (2.4); build `rly ws sync` (2.5); `bwrap` on Linux when installed (6.1 d); agents keep
inheriting the user's CLI settings (6.8).

Done, each with a test, on `main` as `21daed6`: `rly approvals` (9.10); `rly ws sync` with the
daemon route (2.5); `rly sync` and the retry at the next promote (2.18); re-verification
requests per target and `rly gate run --forget-reverify` (2.11); re-verifications in the gate
status (2.12); configuration changes by mode and behind links, trailers in the intent (2.17);
the other refusal names the merge (2.4); one store step for a new state
(`StateStore::append_state_node`, 7.5); 4.4 (for `claude`), 4.5, 4.6, 5.4, 6.20, 6.25, 9.5,
9.6, 9.8, 3.2, 3.3, 3.4; quarantine of planted agent configuration at a spawn (6.4);
`daemon.json` labelled when written and a build-script fixture (6.21); escaped processes ended
on Linux (3.1); a tracked file that became a hard link to outside keeps its recorded content
(6.14); the daemon closes the database before it reports "stopped" (found by QA on Linux); the
5-minute gate retry seen in a test; symbolic-link tests on Linux; `wave6_token_scopes` explains
its next failure.

Not done: `bwrap` (not installed in WSL), 2.15, 6.11 a/b/d, 6.15 d/f/g/i, 6.18 (two daemons
in the same instant), what needs a Mac, Tailscale or real agents in WSL. What is left of each
row is in `KNOWN-LIMITS.md`.

Checks on the final tree: Windows 3 x 813 passed, Linux 3 x 771 passed, no failure; Clippy and
fmt clean on both; smoke 21 of 21 on both; live two-agent run 21 of 21.

The next wave is not about limits: see `KNOWN-LIMITS.md` section 0 and `HANDOFF-LEAD.md`.
