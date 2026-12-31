//! What a Lead agent may ask `rlyd` to start, and how such a request is shown to the operator who
//! has to approve it.
//!
//! Everything in the reason of an approval that comes from an agent, also in an error, is cut, kept
//! on one line and quoted, so that it can neither push Relay's own lines out of sight nor pass for
//! one of them.

use std::fmt::Write;

use rly_core::{
    AdapterMode, ApiHandoffRequest, BusSendRequest, Caller, ComputeProfile, EffortLevel,
    ForkApiRequest, GovernanceMode, HandoffRequest, HandoffTrigger, Result, RlyError,
    SpawnAgentRequest,
};

use crate::text;

/// The CLIs an agent may start or switch another agent to. The runtime runs any other name as a
/// program, with nothing that confines it: only the operator may do that (`rly run --cli <other>`).
const AGENT_CLIS: [&str; 4] = ["claude", "claude-code", "agy", "antigravity"];

/// Longest text of an agent that a reason shows, in characters.
const MAX_AGENT_TEXT: usize = 400;

/// Starts every line that Relay writes.
const RELAY_LINE: &str = "[Relay]";

pub fn check_agent_cli(cli: &str) -> Result<()> {
    if AGENT_CLIS.contains(&cli.trim().to_ascii_lowercase().as_str()) {
        return Ok(());
    }
    Err(RlyError::InvalidArgument(format!(
        "agents can only be started on {} through team control, not on `{cli}`",
        AGENT_CLIS.join(", ")
    )))
}

/// The compute that `req` starts an agent on.
pub fn spawn_compute(req: &SpawnAgentRequest) -> ComputeProfile {
    ComputeProfile {
        cli: req.cli.clone(),
        model: req
            .model
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "default".to_string()),
        effort: req.effort.unwrap_or(EffortLevel::Medium),
    }
}

/// Reason of the approval for a worker that the Lead `caller` wants to start.
pub fn spawn_reason(caller: &str, said: Option<&str>, req: &SpawnAgentRequest) -> String {
    let mut text = agent_line(caller, said);
    let _ = write!(
        text,
        "{RELAY_LINE} Agent `{}` asks to start worker `{}`: {}",
        one_line(caller),
        one_line(&req.name),
        compute_text(&spawn_compute(req), &req.extra_args)
    );
    if let Some(workspace) = &req.workspace_name {
        let _ = write!(text, ", workspace `{}`", one_line(workspace));
    }
    if req.mode == AdapterMode::InteractivePty {
        text.push_str(", in an interactive terminal");
    }
    if let Some(program) = &req.cli_binary_override {
        let _ = write!(
            text,
            ", running the program `{}`",
            one_line(&program.to_string_lossy())
        );
    }
    if !req.env.is_empty() {
        let names: Vec<&str> = req.env.keys().map(String::as_str).collect();
        let _ = write!(text, ", with {} set", one_line(&names.join(", ")));
    }
    match req.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(prompt) => {
            let _ = write!(text, "\n{RELAY_LINE} Its prompt: {}", quote(prompt));
        }
        None => {
            let _ = write!(text, "\n{RELAY_LINE} It gets no prompt.");
        }
    }
    text
}

/// Reason of the approval for the fork `req` that agent `caller` wants to make for another CLI.
pub fn fork_reason(caller: &str, req: &ForkApiRequest) -> String {
    let compute = req.compute.as_ref();
    format!(
        "{RELAY_LINE} Agent `{}` asks to fork workspace `{}` as `{}` for an agent{}",
        one_line(caller),
        one_line(&req.workspace),
        one_line(&req.new_name),
        compute.map_or_else(String::new, |compute| {
            format!(" on {}", compute_text(compute, &[]))
        })
    )
}

/// Added to the reason of an approval for a spawn that only this made necessary: `running` agents
/// run already or are being started, and agents start no more than `limit` by themselves.
pub fn crowd_note(running: usize, limit: u32) -> String {
    format!(
        "\n{RELAY_LINE} {running} agents are running or being started, and `[team] max_agents` in \
         relay.toml is {limit}: beyond that, a spawn that an agent asks for waits for you."
    )
}

/// Refuses a pin that [`pin_reason`] would show only the start of. All of it is posted when the
/// operator approves it, and every agent is told to obey it.
pub fn check_pin_length(req: &BusSendRequest) -> Result<()> {
    let length = one_line(&req.body).chars().count();
    if length <= MAX_AGENT_TEXT {
        return Ok(());
    }
    Err(RlyError::InvalidArgument(format!(
        "a pinned message that waits for the operator's approval has at most {MAX_AGENT_TEXT} \
         characters, so that the operator sees all of it, and this one has {length}. Nothing was \
         posted. Pin the decision in fewer words, and put the details in a message that is not pinned"
    )))
}

/// Reason of the approval for the message `req` that agent `caller` wants pinned. `why` says what
/// keeps it from pinning by itself.
pub fn pin_reason(caller: &str, why: &str, req: &BusSendRequest) -> String {
    format!(
        "{RELAY_LINE} Agent `{}` asks to pin a message on `{}`. Every agent is told to obey what is \
         pinned, also agents that are less confined, so {why}.\n{RELAY_LINE} The message: {}",
        one_line(caller),
        one_line(req.channel.trim()),
        quote(&req.body)
    )
}

/// Added to the reason of an approval that only what is in this line made necessary: agent `caller`
/// works on `caller_cli`, confined, and wants a process on `cli`, which would not be.
pub fn confinement_note(caller: &str, caller_cli: &str, cli: &str) -> String {
    format!(
        "\n{RELAY_LINE} Agent `{}` runs on {}, which Relay confines to its workspace. The new agent, \
         on {}, would not be confined: it runs with all your rights.",
        one_line(caller),
        one_line(caller_cli),
        one_line(cli)
    )
}

/// Added to the reason of an approval for a handoff that only what is in this line made necessary:
/// agent `caller` works on `caller_cli`, confined, and wrote text for the new process of `agent_id`,
/// which works on `cli` and is not.
pub fn foreign_text_note(caller: &str, caller_cli: &str, agent_id: &str, cli: &str) -> String {
    format!(
        "\n{RELAY_LINE} Agent `{caller}` runs on {}, which Relay confines to its workspace. Agent \
         `{}` runs on {}, not confined: it has all your rights. `{caller}` wrote the text for its new \
         process.",
        one_line(caller_cli),
        one_line(agent_id),
        one_line(cli),
        caller = one_line(caller),
    )
}

/// Reason of the approval for a handoff that `caller` wants in a team in `mode`, with what `req`
/// tells the new process.
pub fn handoff_reason(
    mode: GovernanceMode,
    caller: &Caller,
    trigger: HandoffTrigger,
    req: &ApiHandoffRequest,
) -> String {
    let approval = match mode {
        GovernanceMode::Supervised => "Supervised approval",
        GovernanceMode::Autonomous => "Approval",
    };
    let mut text = format!(
        "{approval} required for handoff ({trigger}){}",
        asked_with(caller)
    );
    push_brief(&mut text, "Objective", req.pinned_objective.as_deref());
    push_brief(&mut text, "Summary", req.summary.as_deref());
    push_lists(&mut text, &req.next_actions, &req.ruled_out_paths);
    text
}

/// The agent in whose name something is asked for through team control.
#[derive(Clone, Copy)]
pub struct Lead<'a> {
    pub agent_id: &'a str,
    pub said: Option<&'a str>,
    /// Whose token it is asked with: that agent's, or the operator's.
    pub caller: &'a Caller,
}

/// Reason of the approval for the compute switch `req` to `compute`, requested by `lead` or by an
/// operator (`None`). The new process gets `extra_args`, and with them its permission mode.
pub fn compute_reason(
    lead: Option<Lead>,
    req: &HandoffRequest,
    compute: &ComputeProfile,
    extra_args: &[String],
) -> String {
    let said = lead.and_then(|lead| lead.said);
    let mut text = lead.map_or_else(String::new, |lead| agent_line(lead.agent_id, said));
    let _ = write!(text, "{RELAY_LINE} ");
    if let Some(lead) = lead {
        let _ = write!(text, "Agent `{}` asks to restart", one_line(lead.agent_id));
    } else {
        text.push_str("Restart");
    }
    let _ = write!(
        text,
        " agent `{}` on {}{}",
        one_line(&req.agent_id),
        compute_text(compute, extra_args),
        lead.map_or_else(String::new, |lead| asked_with(lead.caller))
    );
    let summary = req.summary.as_deref().filter(|s| said != Some(s));
    push_brief(&mut text, "Summary", summary);
    push_lists(&mut text, &req.next_actions, &req.ruled_out_paths);
    text
}

/// From the token, not from the request.
fn asked_with(caller: &Caller) -> String {
    match caller.agent_id() {
        Some(agent_id) => format!(", asked with the token of agent `{}`", one_line(agent_id)),
        None => String::new(),
    }
}

/// Adds the part `what` of the brief for a new process, unless it is empty.
fn push_brief(text: &mut String, what: &str, said: Option<&str>) {
    if let Some(said) = said.filter(|s| !s.trim().is_empty()) {
        let _ = write!(
            text,
            "\n{RELAY_LINE} {what} for its new process: {}",
            quote(said)
        );
    }
}

/// Added to the reason of an approval whose action failed. The error can repeat what the agent
/// asked for, such as the name of a worker.
pub fn failure_note(err: &RlyError) -> String {
    format!(
        "\n{RELAY_LINE} Approved, but it failed: {}",
        quote(&err.to_string())
    )
}

fn push_lists(text: &mut String, next_actions: &[String], ruled_out_paths: &[String]) {
    push_brief(text, "Next actions", Some(&next_actions.join("; ")));
    push_brief(text, "Ruled out", Some(&ruled_out_paths.join("; ")));
}

fn compute_text(compute: &ComputeProfile, extra_args: &[String]) -> String {
    let mut text = format!(
        "CLI {}, model {}, effort {}",
        one_line(&compute.cli),
        one_line(&compute.model),
        compute.effort
    );
    match extra_args {
        [] => {}
        [flag, mode] if flag == "--permission-mode" || flag == "--mode" => {
            let _ = write!(text, ", permission mode {}", one_line(mode));
        }
        args => {
            let _ = write!(text, ", arguments {}", quote(&args.join(" ")));
        }
    }
    text
}

fn agent_line(caller: &str, said: Option<&str>) -> String {
    match said.filter(|s| !s.trim().is_empty()) {
        Some(said) => format!("Agent `{}` wrote: {}\n", one_line(caller), quote(said)),
        None => String::new(),
    }
}

/// The start of `text`, in quotes.
fn quote(text: &str) -> String {
    let line = one_line(text);
    let length = line.chars().count();
    if length <= MAX_AGENT_TEXT {
        return format!("\"{line}\"");
    }
    let start: String = line.chars().take(MAX_AGENT_TEXT).collect();
    format!("\"{start}...\" (cut, {length} characters in all)")
}

/// [`text::one_line`], without Relay's own mark.
fn one_line(text: &str) -> String {
    text::one_line(text).replace(RELAY_LINE, "(Relay)")
}
