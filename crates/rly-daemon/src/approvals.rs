//! What a Lead agent may ask `rlyd` to start, and how such a request is shown to the operator who
//! has to approve it.
//!
//! Everything in the reason of an approval that comes from an agent, also in an error, is cut, kept
//! on one line and quoted, so that it can neither push Relay's own lines out of sight nor pass for
//! one of them.

use std::fmt::Write;

use rly_core::{AdapterMode, ComputeProfile, EffortLevel, Result, RlyError, SpawnAgentRequest};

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

/// A compute switch that waits for an approval.
pub struct ComputeSwitch<'a> {
    pub agent_id: &'a str,
    pub compute: &'a ComputeProfile,
    /// Of the running agent. They carry its permission mode over to the new process.
    pub extra_args: &'a [String],
    pub summary: Option<&'a str>,
}

/// Reason of the approval for `switch`, requested by the Lead `caller` with the words `said`, or by
/// an operator (`None`).
pub fn compute_reason(lead: Option<(&str, Option<&str>)>, switch: &ComputeSwitch) -> String {
    let (caller, said) = lead.unwrap_or_default();
    let mut text = agent_line(caller, said);
    let _ = write!(text, "{RELAY_LINE} ");
    if lead.is_some() {
        let _ = write!(text, "Agent `{}` asks to restart", one_line(caller));
    } else {
        text.push_str("Restart");
    }
    let _ = write!(
        text,
        " agent `{}` on {}",
        one_line(switch.agent_id),
        compute_text(switch.compute, switch.extra_args)
    );
    let summary = switch.summary.filter(|s| !s.trim().is_empty());
    if let Some(summary) = summary.filter(|s| said != Some(s)) {
        let _ = write!(
            text,
            "\n{RELAY_LINE} Summary for its new process: {}",
            quote(summary)
        );
    }
    text
}

/// Added to the reason of an approval whose action failed. The error can repeat what the agent
/// asked for, such as the name of a worker.
pub fn failure_note(err: &RlyError) -> String {
    format!(
        "\n{RELAY_LINE} Approved, but it failed: {}",
        quote(&err.to_string())
    )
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

/// `text` without line breaks, terminal escapes, characters that reorder what is shown, and
/// Relay's own mark.
fn one_line(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let shown: String = words
        .join(" ")
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    shown.replace(RELAY_LINE, "(Relay)")
}
