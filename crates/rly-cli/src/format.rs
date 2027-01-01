use std::fmt::Write as _;
use std::path::PathBuf;

use chrono::{DateTime, SecondsFormat, Utc};
use rly_core::{
    AgentMessage, AgentStatus, AgentTelemetry, ApprovalKind, DaemonStatusResponse,
    GateCandidateResult, GateRunError, GateRunOutcome, GateStatus, GovernanceMode, HandoffOutcome,
    HookPreEditResponse, LeaseReleaseResponse, LeaseTouchResponse, LeasesResponse, PendingApproval,
    PromoteResult, ResolveApprovalResponse, Result, RlyError, RuntimeAgentInfo, SelfHealPhase,
    SelfHealResponse, SemanticAlert, SemanticLease, StateNode, TeamBlueprint, TeamUpResponse,
    VerificationReport, VerificationState, WorkspaceEnv, WorkspaceRecord, WorkspaceSyncResponse,
};
use rly_mcp::hook_context_text;
use rly_runtime::AGY_CONFINE_ENV;
use serde::{Deserialize, Serialize};

/// Structured output for `rly init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitOutput {
    pub repo_root: PathBuf,
    pub relay_dir: PathBuf,
    pub db_path: PathBuf,
    pub config_path: PathBuf,
    pub config_written: bool,
    pub shadow_main_ref: String,
    pub shadow_main_tree_sha: String,
    pub verify_cmd: String,
}

/// Structured output for `rly sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOutput {
    pub result: SyncResult,
    /// The branch whose checkout a promote had left behind.
    pub branch: Option<String>,
    /// The commit the checkout is at now, when it was synced.
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncResult {
    NothingToDo,
    Synced,
    /// The branch has other commits since, so what the promote left open does not fit any more.
    MovedOn,
}

/// Structured output for `rly gate run --forget-reverify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetReverifyOutput {
    /// How many requests there were.
    pub forgotten: usize,
}

/// Structured output for `rly rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindOutput {
    pub workspace_id: String,
    pub workspace_name: String,
    pub previous_head_state_id: Option<String>,
    pub state_id: String,
    pub git_tree_sha: String,
    pub intent: String,
}

pub fn to_pretty_json<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)?)
}

pub fn short_sha(sha: &str) -> &str {
    match sha.char_indices().nth(8) {
        Some((idx, _)) => &sha[..idx],
        None => sha,
    }
}

pub fn short_id(id: &str) -> &str {
    match id.char_indices().nth(12) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

pub fn format_timestamp_ms(ts_ms: u64) -> String {
    let millis = i64::try_from(ts_ms).unwrap_or(i64::MAX);
    match DateTime::<Utc>::from_timestamp_millis(millis) {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::Secs, true),
        None => format!("{ts_ms}ms"),
    }
}

pub fn format_init(out: &InitOutput) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "Initialized Relay in {}", out.repo_root.display());
    let _ = writeln!(s, "  Relay dir:   {}", out.relay_dir.display());
    let _ = writeln!(s, "  Database:    {}", out.db_path.display());
    let config_note = if out.config_written {
        "written"
    } else {
        "kept existing (use --force to overwrite)"
    };
    let _ = writeln!(
        s,
        "  Config:      {} ({})",
        out.config_path.display(),
        config_note
    );
    if !out.verify_cmd.is_empty() {
        let _ = writeln!(s, "  Verify cmd:  {}", out.verify_cmd);
    }
    let _ = writeln!(
        s,
        "  Shadow ref:  {} -> {}",
        out.shadow_main_ref,
        short_sha(&out.shadow_main_tree_sha)
    );
    s.trim_end().to_string()
}

pub fn format_workspace_created(ws: &WorkspaceRecord, forked_from: Option<&str>) -> String {
    let mut s = String::new();
    match forked_from {
        Some(src) => {
            let _ = writeln!(s, "Forked workspace `{}` from `{}`", ws.name, src);
        }
        None => {
            let _ = writeln!(s, "Created workspace `{}`", ws.name);
        }
    }
    let _ = writeln!(s, "  ID:          {}", ws.id);
    let _ = writeln!(s, "  Path:        {}", ws.path.display());
    let _ = writeln!(s, "  Agent:       {} ({})", ws.agent_id, ws.role);
    let _ = writeln!(
        s,
        "  Compute:     {}/{} (effort: {})",
        ws.compute.cli, ws.compute.model, ws.compute.effort
    );
    let _ = writeln!(s, "  Base tree:   {}", short_sha(&ws.base_tree_sha));
    if let Some(ref head) = ws.head_state_id {
        let _ = writeln!(s, "  Head state:  {}", head);
    }
    let _ = writeln!(s, "  Port offset: {}", ws.port_offset);
    let _ = writeln!(s, "  Driver:      {}", ws.driver_kind);
    let _ = writeln!(s, "  Status:      {}", ws.status);
    s.trim_end().to_string()
}

pub fn format_workspace_list(workspaces: &[WorkspaceRecord]) -> String {
    if workspaces.is_empty() {
        return "No workspaces found.".to_string();
    }

    let headers = [
        "NAME", "AGENT", "ROLE", "COMPUTE", "PORT", "HEAD", "STATUS", "PATH",
    ];
    let rows: Vec<[String; 8]> = workspaces
        .iter()
        .map(|ws| {
            [
                ws.name.clone(),
                ws.agent_id.clone(),
                ws.role.to_string(),
                format!("{}/{}", ws.compute.cli, ws.compute.model),
                format!("+{}", ws.port_offset),
                ws.head_state_id
                    .as_deref()
                    .map(short_id)
                    .unwrap_or("-")
                    .to_string(),
                ws.status.to_string(),
                ws.path.display().to_string(),
            ]
        })
        .collect();

    let mut widths = [0usize; 7];
    for i in 0..7 {
        widths[i] = headers[i].len();
        for row in &rows {
            widths[i] = widths[i].max(row[i].len());
        }
    }

    let mut s = String::new();
    let _ = writeln!(
        s,
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {:<w6$}  {}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        headers[6],
        headers[7],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
        w6 = widths[6],
    );
    for row in &rows {
        let _ = writeln!(
            s,
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {:<w6$}  {}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            row[6],
            row[7],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
            w6 = widths[6],
        );
    }
    s.trim_end().to_string()
}

pub fn format_workspace_env(env: &WorkspaceEnv) -> String {
    let mut s = String::new();
    for (key, value) in &env.vars {
        let _ = writeln!(s, "{key}={value}");
    }
    s.trim_end().to_string()
}

pub fn format_checkpoint(node: &StateNode) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Checkpoint {} [{}]",
        node.id,
        node.verification.status_label()
    );
    let _ = writeln!(s, "  Workspace: {}", node.workspace_id);
    let _ = writeln!(
        s,
        "  Agent:     {} ({}) via {}/{} [{}]",
        node.agent_id, node.role, node.compute.cli, node.compute.model, node.compute.effort
    );
    let _ = writeln!(s, "  Tree SHA:  {}", node.git_tree_sha);
    let parents = if node.parents.is_empty() {
        "(root)".to_string()
    } else {
        node.parents.join(", ")
    };
    let _ = writeln!(s, "  Parents:   {}", parents);
    let _ = writeln!(s, "  Ready:     {}", node.ready_for_gate);
    let _ = writeln!(s, "  Summary:   {}", node.intent);
    s.trim_end().to_string()
}

pub fn format_rewind(out: &RewindOutput) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Rewound workspace `{}` to StateNode {}",
        out.workspace_name, out.state_id
    );
    if let Some(ref prev) = out.previous_head_state_id {
        let _ = writeln!(s, "  Previous: {}", prev);
    }
    let _ = writeln!(s, "  Tree SHA: {}", out.git_tree_sha);
    let _ = writeln!(s, "  Summary:  {}", out.intent);
    s.trim_end().to_string()
}

fn append_indented_block(out: &mut String, label: &str, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let _ = writeln!(out, "    {label}:");
    for line in trimmed.lines() {
        let _ = writeln!(out, "      {line}");
    }
}

fn append_report_diagnostics(out: &mut String, report: &VerificationReport, is_failure: bool) {
    if !report.summary.is_empty() {
        let _ = writeln!(out, "    Summary:  {}", report.summary);
    }
    if is_failure {
        let blame_ws = report.blamed_workspace_id.as_deref().unwrap_or("unknown");
        let blame_state = report.blamed_state_id.as_deref().unwrap_or("unknown");
        let _ = writeln!(
            out,
            "    Blame:    workspace={blame_ws} state={blame_state}"
        );
    }
    if !report.command.is_empty() {
        let _ = writeln!(
            out,
            "    Command:  `{}` (exit {}, {}ms)",
            report.command, report.exit_code, report.duration_ms
        );
    }
    if !report.conflicts.is_empty() {
        let _ = writeln!(out, "    Conflicts ({}):", report.conflicts.len());
        for c in &report.conflicts {
            let _ = writeln!(out, "      - {}: {}", c.file_path, c.message);
            if let Some(ref markers) = c.conflict_markers {
                for line in markers.trim().lines() {
                    let _ = writeln!(out, "        {line}");
                }
            }
        }
    }
    if is_failure {
        append_indented_block(out, "Stderr", &report.stderr);
        append_indented_block(out, "Stdout", &report.stdout);
    }
}

fn format_gate_candidate(out: &mut String, item: &GateCandidateResult) {
    let label = item.state.status_label();
    let _ = writeln!(
        out,
        "  [{label}] {}  ws={}  agent={}",
        item.state_node_id, item.workspace_id, item.agent_id
    );
    match &item.state {
        VerificationState::Integrated(report) => {
            if let Some(ref sha) = item.shadow_tree_sha {
                let _ = writeln!(out, "    Shadow:   {}", short_sha(sha));
            }
            append_report_diagnostics(out, report, false);
        }
        VerificationState::Failed(report) => {
            append_report_diagnostics(out, report, true);
        }
        VerificationState::Conflict(report) => {
            append_report_diagnostics(out, report, true);
        }
        VerificationState::Queued | VerificationState::Unverified => {}
    }
}

pub fn format_sync(out: &SyncOutput) -> String {
    let branch = out.branch.as_deref().unwrap_or("?");
    match out.result {
        SyncResult::NothingToDo => {
            "Nothing to do: no promote left the checkout behind.".to_string()
        }
        SyncResult::Synced => format!(
            "The checkout of `{branch}` is at commit {} now.",
            short_sha(out.commit.as_deref().unwrap_or("?"))
        ),
        SyncResult::MovedOn => format!(
            "Nothing was changed: `{branch}` has moved on since the promote that left its checkout \
             behind, so Relay cannot bring it in line any more.\n\
             Next: `git status` shows what differs; `git restore --staged --worktree <files>` \
             takes the version of the last commit."
        ),
    }
}

pub fn format_workspace_sync(synced: &WorkspaceSyncResponse) -> String {
    let (name, branch) = (&synced.workspace_name, &synced.onto_branch);
    let commit = short_sha(&synced.onto_commit);
    if synced.up_to_date {
        return format!("Workspace `{name}` is already up to date with `{branch}` ({commit}).");
    }
    let mut s = format!("Synced workspace `{name}` with `{branch}` ({commit}).\n");
    if let Some(state) = &synced.state_id {
        let _ = writeln!(s, "  New state: {state} (not queued for the gate)");
    }
    if synced.conflict_files.is_empty() {
        let _ = write!(
            s,
            "Next: go on working, or `rly checkpoint {name} -m \"<summary>\" --ready` to have it \
             verified."
        );
        return s;
    }
    let _ = writeln!(
        s,
        "Both sides changed the same place in {} file(s):",
        synced.conflict_files.len()
    );
    for file in &synced.conflict_files {
        // The name of a file is an agent's choice, and the text goes to a terminal.
        let file: String = file.chars().filter(|c| !c.is_control()).collect();
        let _ = writeln!(s, "  {file}");
    }
    let _ = write!(
        s,
        "Next: resolve the conflict markers (`<<<<<<<` to `>>>>>>>`) in them, then `rly checkpoint \
         {name} -m \"<summary>\"`. A file without markers, such as an image, has the workspace's \
         version."
    );
    s
}

pub fn format_forget_reverify(forgotten: usize) -> String {
    let what = match forgotten {
        0 => return "No re-verification was requested; nothing to forget.".to_string(),
        1 => "1 requested re-verification".to_string(),
        several => format!("{several} requested re-verifications"),
    };
    format!("Forgot {what}. The gate did not run. A refused `rly promote` asks again.")
}

pub fn format_gate_run(outcome: &GateRunOutcome) -> String {
    let mut s = String::new();
    let integrated = outcome
        .processed
        .iter()
        .filter(|c| matches!(c.state, VerificationState::Integrated(_)))
        .count();
    let failed = outcome
        .processed
        .iter()
        .filter(|c| matches!(c.state, VerificationState::Failed(_)))
        .count();
    let conflicts = outcome
        .processed
        .iter()
        .filter(|c| matches!(c.state, VerificationState::Conflict(_)))
        .count();

    let _ = writeln!(
        s,
        "Shadow Gate run complete (processed={}, integrated={}, failed={}, conflict={})",
        outcome.processed.len(),
        integrated,
        failed,
        conflicts
    );
    let _ = writeln!(s, "Shadow main: {}", outcome.shadow_main_tree_sha);

    if outcome.processed.is_empty() {
        let _ = writeln!(s, "No READY state nodes were queued.");
    } else {
        for item in &outcome.processed {
            format_gate_candidate(&mut s, item);
        }
    }
    if !outcome.not_run.is_empty() {
        let _ = writeln!(
            s,
            "Not run ({}): the gate itself ended in an error here. This is no verdict; the \
             states stay queued for the next run.",
            outcome.not_run.len()
        );
        for failure in &outcome.not_run {
            let what = match (&failure.state_node_id, &failure.workspace_id) {
                (Some(id), Some(ws)) => format!("{id} ({ws})"),
                (Some(id), None) => id.clone(),
                (None, _) => "re-verification for a promote".to_string(),
            };
            let _ = writeln!(s, "  - {what}: {}", failure.error);
        }
    }
    s.trim_end().to_string()
}

fn append_status_group(out: &mut String, title: &str, nodes: &[StateNode], show_diagnostics: bool) {
    let _ = writeln!(out, "{title} ({}):", nodes.len());
    if nodes.is_empty() {
        let _ = writeln!(out, "  (none)");
        return;
    }
    for node in nodes {
        let _ = writeln!(
            out,
            "  - {}  ws={}  agent={}  tree={}  \"{}\"",
            node.id,
            node.workspace_id,
            node.agent_id,
            short_sha(&node.git_tree_sha),
            node.intent
        );
        if show_diagnostics {
            if let Some(report) = node.verification.report() {
                append_report_diagnostics(out, report, true);
            }
        }
    }
}

/// Why the queue above it has no verdicts.
fn append_gate_run_error(out: &mut String, failed: &GateRunError) {
    let _ = writeln!(
        out,
        "  No verdict: the last gate run ended in an error. This is not a verdict on the code, and \
         what is queued stays queued."
    );
    for (at, line) in failed.error.trim().lines().enumerate() {
        let label = if at == 0 { "Error:" } else { "" };
        let _ = writeln!(out, "{}", format!("    {label:<9} {line}").trim_end());
    }
    let runs = if failed.attempts == 1 { "run" } else { "runs" };
    let _ = writeln!(
        out,
        "    In a row: {} {runs}, the last one at {}",
        failed.attempts,
        format_timestamp_ms(failed.failed_at_ms)
    );
    let _ = match failed.next_attempt_at_ms {
        Some(at) => writeln!(
            out,
            "    Next run: rlyd tries again at {}",
            format_timestamp_ms(at)
        ),
        None => writeln!(
            out,
            "    Next run: none planned; `rly gate run` tries again now"
        ),
    };
}

pub fn format_gate_status(status: &GateStatus) -> String {
    let mut s = String::new();
    let shadow_sha = status
        .shadow_main_tree_sha
        .as_deref()
        .unwrap_or("(uninitialized)");
    let _ = writeln!(s, "Shadow Gate Status");
    let _ = writeln!(s, "  Shadow main:      {}", shadow_sha);
    let _ = writeln!(
        s,
        "  Shadow workspace: {}",
        status.shadow_workspace_path.display()
    );
    append_status_group(&mut s, "Queued", &status.queued_nodes, false);
    if let Some(failed) = &status.run_error {
        append_gate_run_error(&mut s, failed);
    }
    append_status_group(&mut s, "Integrated", &status.integrated_nodes, false);
    append_status_group(&mut s, "Failed", &status.failed_nodes, true);
    append_status_group(&mut s, "Conflict", &status.conflict_nodes, true);
    if !status.reverifications.is_empty() {
        let _ = writeln!(s, "Re-verifications (the last one per promote target):");
        for note in &status.reverifications {
            let _ = writeln!(
                s,
                "  - {} [{}] at {}: {}",
                note.target_branch,
                if note.passed { "PASSED" } else { "FAILED" },
                format_timestamp_ms(note.finished_at_ms),
                note.summary
            );
            let _ = writeln!(s, "    States:   {}", note.state_ids.join(", "));
        }
    }
    if !status.shadow_base_notes.is_empty() {
        let _ = writeln!(
            s,
            "Promoted work that new checkpoints are verified without:"
        );
        for note in &status.shadow_base_notes {
            let _ = writeln!(s, "  - {note}");
        }
    }
    s.trim_end().to_string()
}

pub fn format_log(nodes: &[StateNode]) -> String {
    if nodes.is_empty() {
        return "No state nodes recorded.".to_string();
    }

    let mut s = String::new();
    for (idx, node) in nodes.iter().enumerate() {
        if idx > 0 {
            let _ = writeln!(s);
        }
        let status = node.verification.status_label();
        let ready_tag = if node.ready_for_gate && node.verification.is_pending_gate() {
            " [READY]"
        } else {
            ""
        };
        let _ = writeln!(s, "* {} [{status}]{ready_tag}", node.id);
        let parents = if node.parents.is_empty() {
            "(root)".to_string()
        } else {
            node.parents
                .iter()
                .map(|p| short_id(p))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            s,
            "  ws={}  agent={} ({})  compute={}/{}[{}]  tree={}  parents={}",
            node.workspace_id,
            node.agent_id,
            node.role,
            node.compute.cli,
            node.compute.model,
            node.compute.effort,
            short_sha(&node.git_tree_sha),
            parents
        );
        let _ = writeln!(
            s,
            "  time={}  intent={}",
            format_timestamp_ms(node.timestamp_ms),
            node.intent
        );
        if matches!(
            node.verification,
            VerificationState::Failed(_) | VerificationState::Conflict(_)
        ) {
            if let Some(report) = node.verification.report() {
                if !report.summary.is_empty() {
                    let _ = writeln!(s, "  diagnostic={}", report.summary);
                }
                if let Some(ref blamed_ws) = report.blamed_workspace_id {
                    let _ = writeln!(s, "  blame=workspace:{blamed_ws}");
                }
            }
        }
    }
    s.trim_end().to_string()
}

pub fn format_promote(result: &PromoteResult) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Promoted {} state(s) to branch `{}`",
        result.promoted_state_ids.len(),
        result.branch
    );
    let _ = writeln!(s, "  Commit:  {}", result.commit_sha);
    let _ = writeln!(s, "  Tree:    {}", result.tree_sha);
    let _ = writeln!(s, "  States:  {}", result.promoted_state_ids.join(", "));
    if !result.trailers.is_empty() {
        let _ = writeln!(s, "  Trailers:");
        for (key, value) in &result.trailers {
            let _ = writeln!(s, "    {key}: {value}");
        }
    }
    s.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Slice 2 structured output types & formatters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStoppedOutput {
    pub running: bool,
    pub repo_root: PathBuf,
    pub lock_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStopOutput {
    pub stopped: bool,
    pub pid: u32,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamCreateOutput {
    pub path: PathBuf,
    pub blueprint: TeamBlueprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamExportOutput {
    pub name: String,
    pub output_path: Option<PathBuf>,
    pub toml: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachOutput {
    pub agent_id: String,
    pub workspace_id: String,
    pub workspace_path: PathBuf,
    pub cli: String,
    pub model: String,
    pub session_id: Option<String>,
    pub resume: bool,
    pub program: String,
    pub args: Vec<String>,
}

fn governance_label(mode: GovernanceMode) -> &'static str {
    match mode {
        GovernanceMode::Autonomous => "autonomous",
        GovernanceMode::Supervised => "supervised",
    }
}

/// Agents that `rlyd` only remembers: it has their stored totals but has not started them.
pub fn restored_agents(status: &DaemonStatusResponse) -> impl Iterator<Item = &AgentTelemetry> {
    status.telemetry.iter().filter(|telemetry| {
        let known = |agent: &RuntimeAgentInfo| agent.agent_id == telemetry.agent_id;
        !status.agents.iter().any(known)
    })
}

/// What `AgentTelemetry::auto_handoff_off` means to the operator.
pub const AUTO_HANDOFF_OFF: &str = "automatic handoff is off, because a fresh session was already \
                                    at the limit; `rly handoff` still works";

pub fn format_daemon_status(status: &DaemonStatusResponse) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Relay daemon (rlyd) running on http://{}:{} (pid {})",
        status.host, status.port, status.pid
    );
    let _ = writeln!(s, "  Repo:        {}", status.repo_root.display());
    if let Some(ref team) = status.active_team {
        let _ = writeln!(s, "  Team:        {}", team);
    }
    let _ = writeln!(
        s,
        "  Governance:  {}",
        governance_label(status.governance_mode)
    );
    let agent_count = status.agents.len() + restored_agents(status).count();
    let _ = writeln!(s, "  Agents:      {agent_count}");
    for agent in &status.agents {
        let pid_str = agent
            .pid
            .map(|p| format!("pid={p}"))
            .unwrap_or_else(|| "pid=-".to_string());
        let _ = writeln!(
            s,
            "    - {} ({}) [{}/{} {}] status={} {}",
            agent.agent_id,
            agent.role,
            agent.compute.cli,
            agent.compute.model,
            agent.compute.effort,
            agent.status,
            pid_str
        );
        let telemetry = status.telemetry.iter();
        for telemetry in telemetry.filter(|t| t.agent_id == agent.agent_id && t.auto_handoff_off) {
            let _ = writeln!(
                s,
                "      context {:.0}%: {AUTO_HANDOFF_OFF}",
                telemetry.utilization * 100.0
            );
        }
    }
    for agent in restored_agents(status) {
        // The response does not say which role it had.
        let _ = writeln!(
            s,
            "    - {} [{}/{} {}] status={} pid=- tokens={} cost=${:.2} handoffs={}",
            agent.agent_id,
            agent.compute.cli,
            agent.compute.model,
            agent.compute.effort,
            AgentStatus::Stopped,
            agent.usage.billed_tokens(),
            agent.usage.cost_usd,
            agent.handoff_count
        );
    }
    if !status.pending_approvals.is_empty() {
        let _ = writeln!(s, "  Pending approvals: {}", status.pending_approvals.len());
        for approval in &status.pending_approvals {
            let _ = writeln!(
                s,
                "    - {} agent={} reason={}",
                approval.id,
                approval.agent_id,
                indent_continuation(&approval.reason, "      ")
            );
        }
    }
    s.trim_end().to_string()
}

pub fn approval_kind(kind: ApprovalKind) -> &'static str {
    match kind {
        ApprovalKind::ContextHandoff => "context handoff",
        ApprovalKind::ComputeEscalation => "compute escalation",
        ApprovalKind::WorkerSpawn => "worker spawn",
        ApprovalKind::DecisionPin => "pinned decision",
    }
}

/// What waits for the operator. The reasons are shown whole: they are what is being approved.
pub fn format_approvals(waiting: &[PendingApproval]) -> String {
    if waiting.is_empty() {
        return "No approvals are waiting.".to_string();
    }
    let mut s = String::new();
    let _ = writeln!(s, "Waiting for your approval: {}", waiting.len());
    for approval in waiting {
        let _ = writeln!(
            s,
            "\n{}  {}  agent={}  since {}",
            approval.id,
            approval_kind(approval.kind),
            approval.agent_id,
            format_timestamp_ms(approval.created_at_ms)
        );
        let _ = writeln!(s, "  {}", indent_continuation(&approval.reason, "  "));
        if let Some(compute) = &approval.requested_compute {
            let _ = writeln!(
                s,
                "  Compute: {}/{} [{}]",
                compute.cli, compute.model, compute.effort
            );
        }
    }
    let _ = writeln!(
        s,
        "\nAnswer with `rly approvals approve <id>` or `rly approvals reject <id>`."
    );
    s.trim_end().to_string()
}

pub fn format_approval_answer(answer: &ResolveApprovalResponse) -> String {
    let approval = &answer.approval;
    let verdict = if approval.approved == Some(true) {
        "Approved"
    } else {
        "Rejected"
    };
    let mut s = format!(
        "{verdict} {} ({}, agent={})",
        approval.id,
        approval_kind(approval.kind),
        approval.agent_id
    );
    if let Some(outcome) = &answer.handoff {
        s.push('\n');
        s.push_str(&format_handoff_outcome(outcome));
    }
    s
}

/// Text for a list entry: the lines after the first are indented by `indent`, empty ones not.
fn indent_continuation(text: &str, indent: &str) -> String {
    let mut out = String::new();
    for (index, line) in text.trim_end().lines().enumerate() {
        if index > 0 {
            out.push('\n');
            if !line.trim().is_empty() {
                out.push_str(indent);
            }
        }
        out.push_str(line);
    }
    out
}

/// Name the flag that lets a refused configuration change through. Other errors stay as they are.
pub fn explain_promote_refusal(err: RlyError) -> RlyError {
    const FLAG: &str = "--allow-config-change";
    match err {
        RlyError::PromoteConfigChange(detail) if !detail.contains(FLAG) => {
            RlyError::PromoteConfigChange(format!(
                "{detail} (nothing was promoted; review these changes, then accept them with \
                 `rly promote {FLAG}`)"
            ))
        }
        other => other,
    }
}

pub fn format_daemon_stopped(out: &DaemonStoppedOutput) -> String {
    format!(
        "Relay daemon is not running for {} (no live lock at {}).",
        out.repo_root.display(),
        out.lock_path.display()
    )
}

pub fn format_daemon_stop(out: &DaemonStopOutput) -> String {
    format!(
        "Stopped Relay daemon on http://{}:{} (pid {}).",
        out.host, out.port, out.pid
    )
}

pub fn format_team_list(blueprints: &[TeamBlueprint]) -> String {
    if blueprints.is_empty() {
        return "No team blueprints found.".to_string();
    }
    let mut s = String::new();
    for bp in blueprints {
        let _ = writeln!(
            s,
            "- {} [{}] ({} agent(s))",
            bp.team.name,
            governance_label(bp.team.mode),
            bp.agents.len()
        );
        if !bp.team.description.is_empty() {
            let _ = writeln!(s, "  {}", bp.team.description);
        }
        for agent in &bp.agents {
            let _ = writeln!(
                s,
                "    * {} ({}) {}/{} [{}]",
                agent.name, agent.role, agent.cli, agent.default_model, agent.default_effort
            );
        }
    }
    s.trim_end().to_string()
}

pub fn format_team_created(out: &TeamCreateOutput) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Created team blueprint `{}` [{}]",
        out.blueprint.team.name,
        governance_label(out.blueprint.team.mode)
    );
    let _ = writeln!(s, "  Path:   {}", out.path.display());
    let _ = writeln!(s, "  Agents: {}", out.blueprint.agents.len());
    s.trim_end().to_string()
}

pub fn format_team_export(out: &TeamExportOutput) -> String {
    match &out.output_path {
        Some(path) => format!(
            "Exported team blueprint `{}` to {}",
            out.name,
            path.display()
        ),
        None => out.toml.trim_end().to_string(),
    }
}

pub fn format_team_up(resp: &TeamUpResponse) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Team `{}` is up [{}] ({} workspace(s), {} agent(s))",
        resp.blueprint.team.name,
        governance_label(resp.blueprint.team.mode),
        resp.workspaces.len(),
        resp.agents.len()
    );
    for agent in &resp.agents {
        let _ = writeln!(
            s,
            "  - {} ({}) {}/{} [{}] ws={} status={}",
            agent.agent_id,
            agent.role,
            agent.compute.cli,
            agent.compute.model,
            agent.compute.effort,
            agent.workspace_id,
            agent.status
        );
        let mut specs = resp.blueprint.agents.iter();
        let spec = specs.find(|spec| spec.name == agent.agent_id);
        if let Some(mode) = spec.and_then(|spec| spec.permission_mode.as_deref()) {
            // rlyd drops `auto` for a confined agy agent, and only rlyd knows if it is confined.
            let agy = matches!(agent.compute.cli.as_str(), "agy" | "antigravity");
            let note = if agy && mode == "auto" {
                format!(
                    " (ignored unless relay.toml has `[agents.agy] confine = false` or rlyd \
                     runs with {AGY_CONFINE_ENV}=off)"
                )
            } else {
                String::new()
            };
            let _ = writeln!(s, "    permission mode: {mode}{note}");
        }
    }
    s.trim_end().to_string()
}

pub fn format_agent_spawned(agent: &RuntimeAgentInfo) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "Spawned agent `{}` ({})", agent.agent_id, agent.role);
    let _ = writeln!(
        s,
        "  Workspace: {} ({})",
        agent.workspace_id,
        agent.workspace_path.display()
    );
    let _ = writeln!(
        s,
        "  Compute:   {}/{} [{}]",
        agent.compute.cli, agent.compute.model, agent.compute.effort
    );
    let _ = writeln!(s, "  Mode:      {}", agent.mode);
    let _ = writeln!(s, "  Status:    {}", agent.status);
    if let Some(pid) = agent.pid {
        let _ = writeln!(s, "  PID:       {}", pid);
    }
    s.trim_end().to_string()
}

pub fn format_handoff_outcome(outcome: &HandoffOutcome) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Handoff {} completed for agent `{}`",
        outcome.brief.id, outcome.brief.agent_id
    );
    let _ = writeln!(s, "  Anchored state: {}", outcome.anchored_state_node.id);
    let _ = writeln!(
        s,
        "  Compute:        {}/{} [{}] -> {}/{} [{}]",
        outcome.previous_compute.cli,
        outcome.previous_compute.model,
        outcome.previous_compute.effort,
        outcome.new_compute.cli,
        outcome.new_compute.model,
        outcome.new_compute.effort
    );
    let _ = writeln!(s, "  Brief tokens:   {}", outcome.brief.token_count);
    if let Some(pid) = outcome.respawned_pid {
        let _ = writeln!(s, "  Respawned PID:  {}", pid);
    }
    s.trim_end().to_string()
}

pub fn format_bus_message(msg: &AgentMessage) -> String {
    let pin = if msg.pinned { " [PINNED]" } else { "" };
    format!(
        "[{}]{pin} {} ({}): {}",
        msg.channel,
        msg.from_agent,
        short_id(&msg.id),
        msg.body
    )
}

pub fn format_bus_messages(messages: &[AgentMessage]) -> String {
    if messages.is_empty() {
        return "No bus messages found.".to_string();
    }
    let mut s = String::new();
    for msg in messages {
        let pin = if msg.pinned { " [PINNED]" } else { "" };
        let _ = writeln!(
            s,
            "{}  [{}]{pin}  {}: {}",
            format_timestamp_ms(msg.timestamp_ms),
            msg.channel,
            msg.from_agent,
            msg.body
        );
    }
    s.trim_end().to_string()
}

pub fn format_hook_pre_edit(resp: &HookPreEditResponse) -> String {
    let context = hook_context_text(resp);
    if resp.allow {
        return context;
    }
    format!(
        "EDIT BLOCKED by an active soft lease ([semantic] block_on_collision = true)\n{context}"
    )
    .trim_end()
    .to_string()
}

// ---------------------------------------------------------------------------
// Slice 3 formatters
// ---------------------------------------------------------------------------

/// Left-aligned plain-text table; the last column is never padded.
fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let render = |cells: Vec<&str>| {
        cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    std::iter::once(render(headers.to_vec()))
        .chain(
            rows.iter()
                .map(|row| render(row.iter().map(String::as_str).collect())),
        )
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_leases(leases: &[SemanticLease]) -> String {
    if leases.is_empty() {
        return "No active soft leases.".to_string();
    }
    let rows: Vec<Vec<String>> = leases
        .iter()
        .map(|lease| {
            let kind = if lease.symbol_kind.is_empty() {
                "file"
            } else {
                &lease.symbol_kind
            };
            vec![
                lease.agent_id.clone(),
                lease.workspace_id.clone(),
                lease.symbol_name.clone(),
                kind.to_string(),
                lease.file_path.clone(),
                format_timestamp_ms(lease.acquired_at_ms),
            ]
        })
        .collect();
    format_table(
        &["AGENT", "WORKSPACE", "SYMBOL", "KIND", "FILE", "ACQUIRED"],
        &rows,
    )
}

pub fn format_lease_touch(resp: &LeaseTouchResponse) -> String {
    let mut s = if resp.leases.is_empty() {
        "File matches its base; no soft leases held on it.".to_string()
    } else {
        format_leases(&resp.leases)
    };
    if !resp.alerts.is_empty() {
        let _ = write!(s, "\n\nAlerts:\n{}", format_alerts(&resp.alerts));
    }
    s
}

pub fn format_lease_release(workspace: &str, resp: &LeaseReleaseResponse) -> String {
    format!(
        "Released {} soft lease(s) held by `{workspace}`.",
        resp.released
    )
}

pub fn format_alerts(alerts: &[SemanticAlert]) -> String {
    if alerts.is_empty() {
        return "No soft-lease alerts.".to_string();
    }
    alerts
        .iter()
        .map(|alert| {
            format!(
                "{}  {}  [{}]  to {} (editing {})\n  {}",
                format_timestamp_ms(alert.timestamp_ms),
                alert.id,
                alert.kind.as_str(),
                alert.target_agent_id,
                alert.target_file,
                alert.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn on_off(enabled: bool) -> &'static str {
    if enabled {
        "on"
    } else {
        "off"
    }
}

pub fn format_self_heal(heal: &SelfHealResponse) -> String {
    let mut s = format!(
        "Self-heal: {} (auto gate run: {}, max attempts: {})\n",
        on_off(heal.self_heal),
        on_off(heal.auto_run),
        heal.max_attempts
    );
    if heal.agents.is_empty() {
        s.push_str("No agents have failed the Shadow Gate.");
        return s;
    }
    let rows: Vec<Vec<String>> = heal
        .agents
        .iter()
        .map(|status| {
            vec![
                status.agent_id.clone(),
                status.phase.as_str().to_string(),
                format!("{}/{}", status.attempts, status.max_attempts),
                status
                    .last_failed_state_id
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
                if status.prompt_delivered { "yes" } else { "no" }.to_string(),
            ]
        })
        .collect();
    s.push_str(&format_table(
        &[
            "AGENT",
            "PHASE",
            "ATTEMPTS",
            "LAST FAILED STATE",
            "DELIVERED",
        ],
        &rows,
    ));
    s
}

/// Soft-lease and self-heal lines appended to `rly daemon status`; parts the daemon did not
/// answer are left out.
pub fn format_semantic_summary(
    leases: Option<&LeasesResponse>,
    heal: Option<&SelfHealResponse>,
) -> String {
    let mut lines = Vec::new();
    if let Some(resp) = leases {
        lines.push(format!("  Soft leases: {}", resp.leases.len()));
    }
    if let Some(heal) = heal {
        let count = |phase: SelfHealPhase| heal.agents.iter().filter(|a| a.phase == phase).count();
        lines.push(format!(
            "  Self-heal:   {} (awaiting fix: {}, healed: {}, exhausted: {})",
            on_off(heal.self_heal),
            count(SelfHealPhase::AwaitingFix),
            count(SelfHealPhase::Healed),
            count(SelfHealPhase::Exhausted)
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rly_core::{
        AgentRole, ComputeProfile, ConflictDetail, EffortLevel, WorkspaceDriverKind,
        WorkspaceStatus,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn a_listed_file_cannot_send_control_characters_to_the_terminal() {
        let said = format_workspace_sync(&WorkspaceSyncResponse {
            workspace_id: "i".to_string(),
            workspace_name: "ws-a".to_string(),
            onto_branch: "main".to_string(),
            onto_commit: "c".repeat(40),
            up_to_date: false,
            state_id: Some("01J".to_string()),
            conflict_files: vec!["src/\u{1b}[2Ja\r\n\u{9b}31m\u{7}é.rs".to_string()],
        });
        assert!(said.contains("\n  src/[2Ja31mé.rs\n"), "{said:?}");
        assert!(
            !said.contains(|c: char| c.is_control() && c != '\n'),
            "{said:?}"
        );
    }

    fn sample_workspace(name: &str, port_offset: u16, head: Option<&str>) -> WorkspaceRecord {
        WorkspaceRecord {
            id: name.to_string(),
            name: name.to_string(),
            path: PathBuf::from(format!("/repo/.relay/workspaces/{name}")),
            agent_id: format!("agent-{name}"),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: "claude".to_string(),
                model: "sonnet".to_string(),
                effort: EffortLevel::Medium,
            },
            base_tree_sha: "abcdef1234567890abcdef1234567890abcdef12".to_string(),
            head_state_id: head.map(ToString::to_string),
            port_offset,
            driver_kind: WorkspaceDriverKind::WindowsNtfsFallback,
            status: WorkspaceStatus::Active,
            created_at_ms: 1_700_000_000_000,
        }
    }

    fn sample_state_node(id: &str, ws: &str, verification: VerificationState) -> StateNode {
        StateNode {
            id: id.to_string(),
            git_tree_sha: "1234567890abcdef1234567890abcdef12345678".to_string(),
            parents: vec!["01JPARENT00000000000000000".to_string()],
            workspace_id: ws.to_string(),
            agent_id: format!("agent-{ws}"),
            role: AgentRole::Worker,
            compute: ComputeProfile {
                cli: "claude".to_string(),
                model: "sonnet".to_string(),
                effort: EffortLevel::High,
            },
            timestamp_ms: 1_700_000_000_000,
            intent: "add feature".to_string(),
            handoff_id: None,
            ready_for_gate: true,
            touched_symbols: Vec::new(),
            verification,
        }
    }

    #[test]
    fn format_init_shows_config_state_and_shadow_ref() {
        let out = InitOutput {
            repo_root: PathBuf::from("/repo"),
            relay_dir: PathBuf::from("/repo/.relay"),
            db_path: PathBuf::from("/repo/.relay/relay.db"),
            config_path: PathBuf::from("/repo/relay.toml"),
            config_written: false,
            shadow_main_ref: "refs/relay/shadow/main".to_string(),
            shadow_main_tree_sha: "deadbeef1234567890".to_string(),
            verify_cmd: "cargo check".to_string(),
        };
        let text = format_init(&out);
        assert!(text.contains("kept existing"));
        assert!(text.contains("cargo check"));
        assert!(text.contains("refs/relay/shadow/main -> deadbeef"));

        let json = to_pretty_json(&out).expect("json");
        let roundtrip: InitOutput = serde_json::from_str(&json).expect("roundtrip");
        assert_eq!(roundtrip, out);
    }

    #[test]
    fn daemon_status_lists_remembered_agents_as_stopped() {
        let mut status = crate::tui::busy_status();
        assert!(!format_daemon_status(&status).contains("tokens="));

        status.agents.pop();
        let text = format_daemon_status(&status);
        assert!(text.contains("  Agents:      2\n"), "{text}");
        assert_eq!(text.matches("worker-a (worker)").count(), 1, "{text}");
        let row =
            "    - worker-b [claude/haiku low] status=stopped pid=- tokens=1234000 cost=$1.25 \
                   handoffs=1\n";
        assert!(text.contains(row), "{text}");
    }

    /// `KNOWN-LIMITS.md` 5.4.
    #[test]
    fn daemon_status_says_which_agent_gets_no_automatic_handoff() {
        let mut status = crate::tui::busy_status();
        assert!(!format_daemon_status(&status).contains("automatic handoff"));

        status.telemetry[1].auto_handoff_off = true;
        let text = format_daemon_status(&status);
        assert_eq!(
            text.matches("automatic handoff is off").count(),
            1,
            "{text}"
        );
        let mut lines = text
            .lines()
            .skip_while(|line| !line.contains("- worker-b "));
        let after = lines.nth(1).unwrap();
        assert!(
            after.contains("context 90%: automatic handoff is off"),
            "{text}"
        );
    }

    #[test]
    fn approvals_show_the_whole_reason_and_how_to_answer() {
        assert_eq!(format_approvals(&[]), "No approvals are waiting.");

        let mut approval = crate::tui::busy_status().pending_approvals.remove(0);
        approval.reason = format!("[Relay] first\n[Relay] \"{} END\"", "x".repeat(396));
        approval.requested_compute = Some(ComputeProfile {
            cli: "claude".to_string(),
            model: "opus".to_string(),
            effort: rly_core::EffortLevel::High,
        });
        let text = format_approvals(std::slice::from_ref(&approval));
        for part in [
            "Waiting for your approval: 1",
            "01JAPPROVAL1  context handoff  agent=worker-b",
            "\n  [Relay] first\n  [Relay] \"xxx",
            "x END\"",
            "Compute: claude/opus [high]",
            "`rly approvals approve <id>`",
        ] {
            assert!(text.contains(part), "`{part}` is missing in:\n{text}");
        }
    }

    #[test]
    fn daemon_status_indents_the_lines_of_an_approval_reason() {
        let mut status = crate::tui::busy_status();
        status.pending_approvals.truncate(1);
        status.pending_approvals[0].reason = "first\nsecond\n\nthird\n".to_string();
        let text = format_daemon_status(&status);
        assert!(
            text.ends_with(" reason=first\n      second\n\n      third"),
            "{text}"
        );
    }

    #[test]
    fn a_refused_configuration_change_names_the_paths_and_the_flag_once() {
        let explain = |detail: &str| {
            explain_promote_refusal(RlyError::PromoteConfigChange(detail.to_string())).to_string()
        };
        let text = explain("relay.toml, .relay/teams/squad.toml");
        assert!(
            text.contains("relay.toml, .relay/teams/squad.toml")
                && text.contains("`rly promote --allow-config-change`"),
            "{text}"
        );
        assert!(explain("relay.toml; use --allow-config-change")
            .ends_with("relay.toml; use --allow-config-change"));

        let other = explain_promote_refusal(RlyError::PromoteConflict("moved".to_string()));
        assert!(matches!(other, RlyError::PromoteConflict(text) if text == "moved"));
    }

    #[test]
    fn format_team_up_names_only_permission_modes_that_are_set() {
        let agent = |id: &str| {
            json!({
                "agent_id": id, "workspace_id": id, "workspace_path": "/w", "role": "worker",
                "compute": { "cli": "claude", "model": "haiku", "effort": "low" },
                "mode": "structured_stream", "status": "idle", "pid": null, "session_id": null,
                "started_at_ms": 0, "handoff_count": 0, "last_handoff_id": null,
                "last_state_node_id": null
            })
        };
        let spec = |name: &str| {
            json!({
                "name": name, "role": "worker", "cli": "claude",
                "default_model": "haiku", "default_effort": "low"
            })
        };
        let mut editor = spec("editor");
        editor["permission_mode"] = json!("accept-edits");
        let resp: TeamUpResponse = serde_json::from_value(json!({
            "blueprint": {
                "team": { "name": "squad", "mode": "autonomous" },
                "agents": [spec("reader"), editor]
            },
            "workspaces": [],
            "agents": [agent("reader"), agent("editor")]
        }))
        .unwrap();
        let text = format_team_up(&resp);
        assert_eq!(text.matches("permission mode").count(), 1, "{text}");
        assert!(
            text.ends_with("permission mode: accept-edits"),
            "it belongs to the last agent: {text}"
        );

        let mut auto = resp;
        auto.blueprint.agents[1].permission_mode = Some("auto".to_string());
        assert!(format_team_up(&auto).ends_with("permission mode: auto"));
        auto.agents[1].compute.cli = "agy".to_string();
        assert!(format_team_up(&auto).ends_with(
            "permission mode: auto (ignored unless relay.toml has `[agents.agy] confine = false` \
             or rlyd runs with RLY_AGY_CONFINE=off)"
        ));
    }

    #[test]
    fn format_workspace_list_and_env() {
        assert_eq!(format_workspace_list(&[]), "No workspaces found.");

        let ws1 = sample_workspace("ws-good", 100, Some("01JSTATE000000000000000001"));
        let ws2 = sample_workspace("ws-broken", 200, None);
        let table = format_workspace_list(&[ws1, ws2]);
        assert!(table.contains("NAME"));
        assert!(table.contains("ws-good"));
        assert!(table.contains("+100"));
        assert!(table.contains("ws-broken"));
        assert!(table.contains("+200"));

        let mut vars = BTreeMap::new();
        vars.insert("RLY_PORT_OFFSET".to_string(), "100".to_string());
        vars.insert("RLY_WORKSPACE_ID".to_string(), "ws-good".to_string());
        vars.insert("SCCACHE_DIR".to_string(), "/cache/sccache".to_string());
        let env = WorkspaceEnv {
            workspace_id: "ws-good".to_string(),
            port_offset: 100,
            vars,
        };
        let env_text = format_workspace_env(&env);
        assert_eq!(
            env_text,
            "RLY_PORT_OFFSET=100\nRLY_WORKSPACE_ID=ws-good\nSCCACHE_DIR=/cache/sccache"
        );
    }

    #[test]
    fn format_gate_run_surfaces_blame_diagnostics_and_conflicts() {
        let failed_report = VerificationReport {
            command: "cargo check".to_string(),
            exit_code: 101,
            stdout: String::new(),
            stderr: "error[E0061]: this function takes 2 arguments but 1 argument was supplied"
                .to_string(),
            duration_ms: 420,
            blamed_workspace_id: Some("ws-broken".to_string()),
            blamed_state_id: Some("01JFAIL0000000000000000001".to_string()),
            conflicts: Vec::new(),
            summary: "verification failed with exit code 101".to_string(),
        };
        let conflict_report = VerificationReport {
            command: "git merge-tree".to_string(),
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 15,
            blamed_workspace_id: Some("ws-conflict".to_string()),
            blamed_state_id: Some("01JCONF0000000000000000002".to_string()),
            conflicts: vec![ConflictDetail {
                file_path: "src/lib.rs".to_string(),
                message: "content conflict".to_string(),
                conflict_markers: Some("<<<<<<< ours\n=======\n>>>>>>> theirs".to_string()),
            }],
            summary: "merge conflict in 1 file".to_string(),
        };
        let ok_report = VerificationReport {
            command: "cargo check".to_string(),
            exit_code: 0,
            stdout: "Finished".to_string(),
            stderr: String::new(),
            duration_ms: 310,
            blamed_workspace_id: None,
            blamed_state_id: None,
            conflicts: Vec::new(),
            summary: "verification passed".to_string(),
        };

        let outcome = GateRunOutcome {
            processed: vec![
                GateCandidateResult {
                    state_node_id: "01JFAIL0000000000000000001".to_string(),
                    workspace_id: "ws-broken".to_string(),
                    agent_id: "agent-broken".to_string(),
                    state: VerificationState::Failed(failed_report),
                    shadow_tree_sha: None,
                    reverify_target: None,
                },
                GateCandidateResult {
                    state_node_id: "01JCONF0000000000000000002".to_string(),
                    workspace_id: "ws-conflict".to_string(),
                    agent_id: "agent-conflict".to_string(),
                    state: VerificationState::Conflict(conflict_report),
                    shadow_tree_sha: None,
                    reverify_target: None,
                },
                GateCandidateResult {
                    state_node_id: "01JGOOD0000000000000000003".to_string(),
                    workspace_id: "ws-good".to_string(),
                    agent_id: "agent-good".to_string(),
                    state: VerificationState::Integrated(ok_report),
                    shadow_tree_sha: Some("9999aaaa0000bbbb".to_string()),
                    reverify_target: None,
                },
            ],
            shadow_main_tree_sha: "9999aaaa0000bbbb".to_string(),
            not_run: Vec::new(),
        };

        let text = format_gate_run(&outcome);
        assert!(text.contains("processed=3, integrated=1, failed=1, conflict=1"));
        assert!(text.contains("[FAILED] 01JFAIL0000000000000000001"));
        assert!(text.contains("Blame:    workspace=ws-broken state=01JFAIL0000000000000000001"));
        assert!(text.contains("error[E0061]"));
        assert!(text.contains("[CONFLICT] 01JCONF0000000000000000002"));
        assert!(text.contains("src/lib.rs: content conflict"));
        assert!(text.contains("[VERIFIED_INTEGRATED] 01JGOOD0000000000000000003"));
        assert!(!text.contains("Not run"));

        // What the run could not judge is said, apart from the verdicts (6.22).
        let failure = |id: Option<&str>, error: &str| rly_core::GateRunFailure {
            state_node_id: id.map(str::to_string),
            workspace_id: id.map(|_| "ws-stuck".to_string()),
            error: error.to_string(),
        };
        let outcome = GateRunOutcome {
            not_run: vec![
                failure(Some("01JSTUCK000000000000000004"), "git merge-tree failed"),
                failure(None, "shadow workspace is locked"),
            ],
            ..outcome
        };
        let text = format_gate_run(&outcome);
        assert!(text.contains("processed=3, integrated=1, failed=1, conflict=1"));
        assert!(text.contains("Not run (2): the gate itself ended in an error here."));
        assert!(text.contains("This is no verdict"));
        assert!(text.contains("  - 01JSTUCK000000000000000004 (ws-stuck): git merge-tree failed"));
        assert!(text.contains("  - re-verification for a promote: shadow workspace is locked"));
    }

    #[test]
    fn format_log_and_promote_output() {
        let node = sample_state_node(
            "01JNODE0000000000000000001",
            "ws-good",
            VerificationState::Queued,
        );
        let log_text = format_log(&[node]);
        assert!(log_text.contains("01JNODE0000000000000000001"));
        assert!(log_text.contains("[QUEUED] [READY]"));
        assert!(log_text.contains("ws=ws-good"));
        assert!(log_text.contains("intent=add feature"));

        let promote = PromoteResult {
            commit_sha: "fedcba9876543210fedcba9876543210fedcba98".to_string(),
            branch: "main".to_string(),
            tree_sha: "1122334455667788112233445566778811223344".to_string(),
            promoted_state_ids: vec!["01JNODE0000000000000000001".to_string()],
            trailers: vec![
                ("Agent-Id".to_string(), "agent-ws-good".to_string()),
                ("Agent-Cli".to_string(), "claude".to_string()),
                ("Team-Blueprint".to_string(), "relay-wave1".to_string()),
                ("Verified-By".to_string(), "cargo check".to_string()),
                (
                    "Relay-State".to_string(),
                    "01JNODE0000000000000000001".to_string(),
                ),
            ],
        };
        let text = format_promote(&promote);
        assert!(text.contains("Promoted 1 state(s) to branch `main`"));
        assert!(text.contains("Commit:  fedcba9876543210fedcba9876543210fedcba98"));
        assert!(text.contains("Agent-Id: agent-ws-good"));
        assert!(text.contains("Relay-State: 01JNODE0000000000000000001"));
    }

    #[test]
    fn format_gate_status_includes_all_buckets() {
        let status = GateStatus {
            shadow_main_tree_sha: Some("aaaabbbbccccdddd".to_string()),
            shadow_workspace_path: PathBuf::from("/repo/.relay/shadow"),
            queued_nodes: vec![sample_state_node(
                "01JQUEUED00000000000000001",
                "ws-q",
                VerificationState::Queued,
            )],
            integrated_nodes: Vec::new(),
            failed_nodes: Vec::new(),
            conflict_nodes: Vec::new(),
            run_error: None,
            shadow_base_notes: Vec::new(),
            reverifications: Vec::new(),
        };
        let text = format_gate_status(&status);
        assert!(text.contains("Shadow main:      aaaabbbbccccdddd"));
        assert!(text.contains("Queued (1):"));
        assert!(text.contains("Integrated (0):"));
        assert!(text.contains("Failed (0):"));
        assert!(text.contains("Conflict (0):"));
        assert!(!text.contains("No verdict"));
        assert!(!text.contains("Promoted work"));

        assert!(!text.contains("Re-verifications"));

        // 2.12: a re-verification is the verdict of no state, so it has its own section.
        let note = |target: &str, passed: bool, summary: &str| rly_core::ReverificationNote {
            target_branch: target.to_string(),
            state_ids: vec!["01JFIRST".to_string(), "01JSECOND".to_string()],
            passed,
            summary: summary.to_string(),
            finished_at_ms: 0,
        };
        let status = GateStatus {
            reverifications: vec![
                note("main", false, "cargo test: exit 101"),
                note("release", true, "exit 0"),
            ],
            ..status
        };
        let text = format_gate_status(&status);
        for part in [
            "Re-verifications (the last one per promote target):\n  - main [FAILED] at 1970-",
            ": cargo test: exit 101\n    States:   01JFIRST, 01JSECOND\n  - release [PASSED] at ",
            ": exit 0\n",
            "Failed (0):",
        ] {
            assert!(text.contains(part), "`{part}` is missing in:\n{text}");
        }

        // 2.7, 2.9: what the shadow base leaves out is said.
        let status = GateStatus {
            shadow_base_notes: vec!["Branch `release` is gone.".to_string()],
            ..status
        };
        let text = format_gate_status(&status);
        let said = "Promoted work that new checkpoints are verified without:\n  - Branch `release` is gone.";
        assert!(text.ends_with(said), "{text}");
    }

    #[test]
    fn format_gate_status_shows_a_run_that_ended_in_an_error() {
        let mut status = GateStatus {
            shadow_main_tree_sha: None,
            shadow_workspace_path: PathBuf::from("/repo/.relay/shadow"),
            queued_nodes: vec![sample_state_node(
                "01JQUEUED00000000000000001",
                "ws-q",
                VerificationState::Queued,
            )],
            integrated_nodes: Vec::new(),
            failed_nodes: Vec::new(),
            conflict_nodes: Vec::new(),
            shadow_base_notes: Vec::new(),
            reverifications: Vec::new(),
            run_error: Some(GateRunError {
                error: "Git error: first\nRelay: this command ran confined. Set `[verification] \
                        sandbox = \"off\"` in relay.toml.\n"
                    .to_string(),
                state_ids: vec!["01JQUEUED00000000000000001".to_string()],
                attempts: 3,
                failed_at_ms: 1_700_000_000_000,
                next_attempt_at_ms: Some(1_700_000_060_000),
            }),
        };
        let text = format_gate_status(&status);
        let (_, below_queue) = text.split_once("Queued (1):\n").unwrap();
        let (shown, _) = below_queue.split_once("Integrated (0):").unwrap();
        let (_, shown) = shown.split_once('\n').unwrap();
        assert_eq!(
            shown,
            "  No verdict: the last gate run ended in an error. This is not a verdict on the \
             code, and what is queued stays queued.\n    \
             Error:    Git error: first\n              \
             Relay: this command ran confined. Set `[verification] sandbox = \"off\"` in \
             relay.toml.\n    \
             In a row: 3 runs, the last one at 2023-11-14T22:13:20Z\n    \
             Next run: rlyd tries again at 2023-11-14T22:14:20Z\n"
        );

        let failed = status.run_error.as_mut().unwrap();
        failed.attempts = 1;
        failed.next_attempt_at_ms = None;
        let text = format_gate_status(&status);
        assert!(text.contains("In a row: 1 run, "), "{text}");
        assert!(text.contains("Next run: none planned; `rly gate run`"));
    }

    #[test]
    fn format_slice2_bus_hook_and_daemon_outputs() {
        let msg = AgentMessage {
            id: "01JMSG00000000000000000001".to_string(),
            channel: "#team-decisions".to_string(),
            from_agent: "lead".to_string(),
            state_node_id: String::new(),
            pinned: true,
            body: "Keep API typed".to_string(),
            timestamp_ms: 1_700_000_000_000,
        };
        let single = format_bus_message(&msg);
        assert!(single.contains("[#team-decisions] [PINNED]"));
        assert!(single.contains("Keep API typed"));

        let list = format_bus_messages(std::slice::from_ref(&msg));
        assert!(list.contains("[#team-decisions] [PINNED]"));
        assert_eq!(format_bus_messages(&[]), "No bus messages found.");

        let hook = HookPreEditResponse {
            allow: true,
            alerts: Vec::new(),
            team_decisions: vec![msg],
            injected_context: String::new(),
            collisions: Vec::new(),
        };
        let hook_text = format_hook_pre_edit(&hook);
        assert!(hook_text.contains("#team-decisions:"));
        assert!(hook_text.contains("Keep API typed"));

        let stopped = DaemonStoppedOutput {
            running: false,
            repo_root: PathBuf::from("/repo"),
            lock_path: PathBuf::from("/repo/.relay/daemon.json"),
        };
        assert!(format_daemon_stopped(&stopped).contains("not running"));
    }

    fn sample_lease(symbol: &str, kind: &str) -> SemanticLease {
        SemanticLease {
            id: "01JLEASE".to_string(),
            workspace_id: "ws-auth".to_string(),
            agent_id: "worker-auth".to_string(),
            file_path: "src/auth/session.ts".to_string(),
            symbol_name: symbol.to_string(),
            symbol_kind: kind.to_string(),
            acquired_at_ms: 1_700_000_000_000,
        }
    }

    fn sample_alert() -> SemanticAlert {
        SemanticAlert {
            id: "01JALERT".to_string(),
            kind: rly_core::LeaseCollisionKind::ImportCoupled,
            lease_id: "01JLEASE".to_string(),
            holder_agent_id: "worker-auth".to_string(),
            holder_workspace_id: "ws-auth".to_string(),
            target_agent_id: "worker-checkout".to_string(),
            target_file: "src/checkout.ts".to_string(),
            lease_file_path: "src/auth/session.ts".to_string(),
            symbol_name: "UserSession".to_string(),
            message: "SEMANTIC ALERT: 'worker-auth' holds an active lease".to_string(),
            timestamp_ms: 1_700_000_000_000,
        }
    }

    fn sample_heal(phase: SelfHealPhase, delivered: bool) -> rly_core::SelfHealStatus {
        rly_core::SelfHealStatus {
            agent_id: "worker-b".to_string(),
            workspace_id: "ws-b".to_string(),
            phase,
            attempts: 2,
            max_attempts: 3,
            last_failed_state_id: Some("01JSTATE".to_string()),
            last_diagnostic: None,
            healed_state_id: None,
            prompt_delivered: delivered,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn format_leases_and_alerts() {
        assert_eq!(format_leases(&[]), "No active soft leases.");
        let text = format_leases(&[
            sample_lease("UserSession", "interface"),
            sample_lease("*", ""),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].find("KIND"), lines[1].find("interface"));
        assert_eq!(lines[0].find("KIND"), lines[2].find("file"));
        assert!(lines[1].contains("src/auth/session.ts"));

        assert_eq!(format_alerts(&[]), "No soft-lease alerts.");
        let alerts = format_alerts(&[sample_alert()]);
        assert!(alerts.contains("[import_coupled]  to worker-checkout (editing src/checkout.ts)"));
        assert!(alerts.contains("SEMANTIC ALERT:"));

        let touched = format_lease_touch(&LeaseTouchResponse {
            leases: Vec::new(),
            alerts: vec![sample_alert()],
        });
        assert!(touched.contains("no soft leases"));
        assert!(touched.contains("Alerts:"));
        assert_eq!(
            format_lease_release("ws-auth", &LeaseReleaseResponse { released: 2 }),
            "Released 2 soft lease(s) held by `ws-auth`."
        );
    }

    #[test]
    fn format_self_heal_table_and_daemon_summary() {
        let mut heal = SelfHealResponse {
            auto_run: true,
            self_heal: true,
            max_attempts: 3,
            agents: Vec::new(),
        };
        assert!(format_self_heal(&heal).contains("No agents have failed"));

        heal.agents = vec![
            sample_heal(SelfHealPhase::AwaitingFix, true),
            sample_heal(SelfHealPhase::Exhausted, false),
        ];
        let table = format_self_heal(&heal);
        let row = table.lines().nth(2).unwrap();
        for cell in ["worker-b", "awaiting_fix", "2/3", "01JSTATE", "yes"] {
            assert!(row.contains(cell), "missing {cell}: {table}");
        }

        let leases = LeasesResponse {
            leases: vec![sample_lease("UserSession", "interface")],
        };
        let summary = format_semantic_summary(Some(&leases), Some(&heal));
        assert!(summary.contains("Soft leases: 1"));
        assert!(summary.contains("awaiting fix: 1, healed: 0, exhausted: 1"));
        assert_eq!(format_semantic_summary(None, None), "");
    }

    #[test]
    fn format_hook_text_reports_blocked_edits() {
        let mut resp = rly_mcp::safe_allow_response();
        assert_eq!(format_hook_pre_edit(&resp), "");
        resp.injected_context = "SEMANTIC ALERT: x".to_string();
        assert_eq!(format_hook_pre_edit(&resp), "SEMANTIC ALERT: x");
        resp.allow = false;
        let blocked = format_hook_pre_edit(&resp);
        assert!(blocked.starts_with("EDIT BLOCKED"));
        assert!(blocked.ends_with("SEMANTIC ALERT: x"));
    }
}
