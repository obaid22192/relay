use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use rly_core::{AgentRole, EffortLevel, GovernanceMode, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT};

/// Relay (`rly`) — Verification-gated multi-agent VCS, runtime & Shadow Gate CLI.
#[derive(Debug, Parser)]
#[command(
    name = "rly",
    version,
    about = "Relay (rly): AgentVCS, isolated workspaces, cross-vendor runtime, and Shadow Gate",
    after_help = format!("Keys in `rly tui`:\n{}", crate::tui::KEYS_HELP),
    propagate_version = true
)]
pub struct Cli {
    /// Path to the Git repository (defaults to discovering the repo root from the current directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Initialize Relay (.relay/, relay.db, relay.toml, refs/relay/shadow/main) in a Git repository.
    Init(InitArgs),

    /// Create, list, inspect, or sync isolated agent workspaces.
    Ws(WsArgs),

    /// Snapshot a workspace into an immutable AgentVCS StateNode.
    Checkpoint(CheckpointArgs),

    /// Rewind a workspace's tracked files to a prior StateNode.
    Rewind(RewindArgs),

    /// Fork an existing workspace into a new isolated workspace at its current state.
    Fork(ForkArgs),

    /// Run or inspect the Sequential Speculative Shadow Merge Queue.
    Gate(GateArgs),

    /// Display the AgentVCS StateNode DAG and verification statuses.
    Log(LogArgs),

    /// Compile VERIFIED_INTEGRATED states into a clean canonical Git commit with provenance trailers.
    Promote(PromoteArgs),

    /// Bring the checkout in line after a promote that moved its branch but could not update it.
    ///
    /// That promote said "Promoted, but the checkout was not updated". Files with edits of your own
    /// are never overwritten: then this says what is in the way, and can be run again.
    Sync,

    /// Boot a Team Blueprint on `rlyd` (starting the daemon if needed).
    Up(UpArgs),

    /// Manage the `rlyd` background daemon (status, stop, serve).
    Daemon(DaemonArgs),

    /// List, create, or export reusable Team Blueprints (`.relay/teams/*.toml`).
    Team(TeamArgs),

    /// Spawn an ad-hoc agent in an isolated workspace via `rlyd`.
    Run(RunArgs),

    /// Attach to or resume a managed agent session interactively.
    Attach(AttachArgs),

    /// Open the live dashboard: agents, State DAG, Shadow Gate, approvals (requires `rlyd`).
    Tui(TuiArgs),

    /// Print the address of the read-only operator web page (requires `rlyd`).
    Ui(UiArgs),

    /// Trigger deterministic `Checkpoint -> HandoffBrief -> Respawn` for an agent.
    Handoff(HandoffArgs),

    /// Switch or escalate an agent's CLI, model, or reasoning effort via respawn.
    Compute(ComputeArgs),

    /// List what waits for the operator's approval, or answer it (requires `rlyd`).
    ///
    /// Without a subcommand: every request that waits, with its id, its kind, the agent it is
    /// about and its whole text. Only the operator answers; an agent is refused.
    Approvals(ApprovalsArgs),

    /// Publish or read messages on `rly-bus` (`#team-decisions`, `dm:<agent>`, etc.).
    Bus(BusArgs),

    /// Serve the minimal MCP JSON-RPC 2.0 stdio bridge to `rlyd`.
    Mcp(McpArgs),

    /// List, refresh, or release symbol-level soft leases held by agents (requires `rlyd`).
    Leases(LeasesArgs),

    /// List soft-lease alerts delivered to agents (requires `rlyd`).
    Alerts(AlertsArgs),

    /// Ephemeral CLI hook shim invoked by coding CLIs around file edits.
    Hook(HookArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Verification command to write into relay.toml (`verification.command`).
    ///
    /// The Shadow Gate runs it in a shell and waits for that shell. Whatever the command leaves
    /// running is stopped when its shell exits, so a command that needs background work must wait
    /// for it itself.
    #[arg(long = "verify-cmd", value_name = "CMD")]
    pub verify_cmd: Option<String>,

    /// Overwrite an existing relay.toml and reset refs/relay/shadow/main to HEAD.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct WsArgs {
    #[command(subcommand)]
    pub command: WsCommand,
}

#[derive(Debug, Subcommand)]
pub enum WsCommand {
    /// Materialize a new isolated workspace from the repository HEAD tree.
    Create(WsCreateArgs),

    /// List all registered Relay workspaces.
    List,

    /// Bring the commits of a branch into a workspace, as a new checkpoint.
    ///
    /// For a workspace that is behind: its work is merged with what the branch has now. Where both
    /// changed the same lines, the files get conflict markers and are listed; resolve them, then
    /// `rly checkpoint`. The new checkpoint is not queued for the gate.
    ///
    /// Refused while the workspace has edits that no checkpoint holds.
    Sync(WsSyncArgs),

    /// Print deterministic isolation and shared-cache environment variables for a workspace.
    Env(WsEnvArgs),
}

#[derive(Debug, Args)]
pub struct WsSyncArgs {
    /// Workspace name or ID.
    pub workspace: String,

    /// Branch to take the commits from (defaults to the one `rly promote` would commit to).
    #[arg(long, value_name = "BRANCH")]
    pub onto: Option<String>,
}

#[derive(Debug, Args)]
pub struct WsCreateArgs {
    /// Unique workspace name (materialized under .relay/workspaces/<name>).
    pub name: String,

    /// Agent identifier associated with this workspace (defaults to the workspace name).
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Coding CLI identifier (e.g., claude, agy, manual).
    #[arg(long, value_name = "CLI")]
    pub cli: Option<String>,

    /// Model name (e.g., sonnet, opus, gemini-3-pro).
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Reasoning effort level (none|low|medium|high|xhigh|max).
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<EffortLevel>,

    /// Agent role (lead|worker|verifier).
    #[arg(long, value_name = "ROLE")]
    pub role: Option<AgentRole>,
}

#[derive(Debug, Args)]
pub struct WsEnvArgs {
    /// Workspace name or ID.
    pub name: String,
}

#[derive(Debug, Args)]
pub struct CheckpointArgs {
    /// Workspace name or ID to snapshot.
    pub ws: String,

    /// Summary / intent message describing this StateNode.
    #[arg(short = 'm', long = "message", value_name = "SUMMARY")]
    pub message: String,

    /// Mark this StateNode as READY and enqueue it for the Shadow Gate.
    #[arg(long)]
    pub ready: bool,

    /// Override agent identifier for this checkpoint.
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Override CLI identifier for this checkpoint.
    #[arg(long, value_name = "CLI")]
    pub cli: Option<String>,

    /// Override model name for this checkpoint.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Override reasoning effort level (none|low|medium|high|xhigh|max).
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<EffortLevel>,
}

#[derive(Debug, Args)]
pub struct RewindArgs {
    /// Workspace name or ID to rewind.
    pub ws: String,

    /// Target StateNode ID (or unambiguous prefix).
    pub state_id: String,
}

#[derive(Debug, Args)]
pub struct ForkArgs {
    /// Source workspace name or ID.
    pub ws: String,

    /// Name of the new forked workspace.
    pub new_name: String,

    /// Agent identifier for the forked workspace (defaults to the new workspace name).
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Override CLI identifier for the forked workspace.
    #[arg(long, value_name = "CLI")]
    pub cli: Option<String>,

    /// Override model name for the forked workspace.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Override reasoning effort level (none|low|medium|high|xhigh|max).
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<EffortLevel>,

    /// Override agent role (lead|worker|verifier).
    #[arg(long, value_name = "ROLE")]
    pub role: Option<AgentRole>,
}

#[derive(Debug, Args)]
pub struct GateArgs {
    #[command(subcommand)]
    pub command: GateCommand,
}

#[derive(Debug, Subcommand)]
pub enum GateCommand {
    /// Process queued READY StateNodes sequentially against refs/relay/shadow/main.
    Run(GateRunArgs),

    /// Show current shadow-main state and queued/integrated/failed/conflicted nodes.
    Status,

    /// Show closed-loop self-heal state per agent (requires `rlyd`).
    Heal,
}

#[derive(Debug, Args)]
pub struct GateRunArgs {
    /// Run nothing; forget the re-verifications that refused promotes asked for.
    ///
    /// A refused `rly promote` leaves a request, and every gate run verifies what it asked for
    /// until that is done. Use this when a request fails every time, or when the work will not be
    /// promoted after all. The next refused promote asks again.
    #[arg(long)]
    pub forget_reverify: bool,
}

#[derive(Debug, Args)]
pub struct LogArgs {
    /// Filter state nodes to a single workspace name or ID.
    #[arg(long = "ws", value_name = "NAME")]
    pub ws: Option<String>,
}

#[derive(Debug, Args)]
pub struct PromoteArgs {
    /// Target canonical Git branch (defaults to current branch or relay.toml git.default_branch).
    #[arg(long, value_name = "NAME")]
    pub branch: Option<String>,

    /// Team blueprint name to record in the `Team-Blueprint:` trailer.
    #[arg(long, value_name = "NAME")]
    pub team: Option<String>,

    /// Custom commit message subject/body.
    #[arg(short = 'm', long = "message", value_name = "MSG")]
    pub message: Option<String>,

    /// Promote verified states belonging only to the specified workspace name or ID.
    #[arg(long = "ws", value_name = "NAME")]
    pub ws: Option<String>,

    /// Accept changes to Relay's own configuration (`relay.toml`, `.relay/teams/`). They decide
    /// what the next `rlyd` runs, so promote refuses them without this flag.
    #[arg(long)]
    pub allow_config_change: bool,
}

// ---------------------------------------------------------------------------
// Slice 2 CLI argument definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Args)]
pub struct UpArgs {
    /// Team blueprint name (e.g., `feature-squad`).
    #[arg(long, value_name = "NAME")]
    pub team: String,

    /// Port to bind `rlyd` if starting a new daemon.
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_DAEMON_PORT)]
    pub port: u16,

    /// Run `rlyd` in the foreground instead of returning after team boot.
    #[arg(long)]
    pub foreground: bool,

    /// Materialize workspaces and register agents without spawning external CLI binaries.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Show live `rlyd` status, active agents, telemetry, and pending approvals.
    Status,

    /// Stop the running `rlyd` and wait until it has closed its database.
    ///
    /// After that, another `rlyd` can start. Fails when it is still closing after two minutes.
    Stop,

    /// Run `rlyd` in the foreground serving the HTTP/JSON-RPC + WebSocket API.
    Serve(DaemonServeArgs),
}

#[derive(Debug, Args)]
pub struct DaemonServeArgs {
    /// Localhost bind address (defaults to 127.0.0.1).
    #[arg(long, value_name = "HOST", default_value = DEFAULT_DAEMON_HOST)]
    pub host: String,

    /// TCP port to bind (defaults to 7501; use 0 for an ephemeral port).
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_DAEMON_PORT)]
    pub port: u16,

    /// Optional Team Blueprint to load automatically on startup.
    #[arg(long, value_name = "NAME")]
    pub team: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum GovernanceModeArg {
    Autonomous,
    Supervised,
}

impl From<GovernanceModeArg> for GovernanceMode {
    fn from(value: GovernanceModeArg) -> Self {
        match value {
            GovernanceModeArg::Autonomous => GovernanceMode::Autonomous,
            GovernanceModeArg::Supervised => GovernanceMode::Supervised,
        }
    }
}

#[derive(Debug, Args)]
pub struct TeamArgs {
    #[command(subcommand)]
    pub command: TeamCommand,
}

#[derive(Debug, Subcommand)]
pub enum TeamCommand {
    /// List available Team Blueprints.
    List,

    /// Create a starter Team Blueprint under `.relay/teams/<name>.toml`.
    ///
    /// A headless `claude` agent cannot edit files by default. To allow it, set
    /// `permission_mode = "accept-edits"` (or `auto`, `plan`) on that agent in the blueprint.
    /// `agy` agents can edit files without it, but only in their workspace: see
    /// `rly run --help`.
    Create(TeamCreateArgs),

    /// Export a Team Blueprint as TOML to stdout or a file.
    Export(TeamExportArgs),
}

#[derive(Debug, Args)]
pub struct TeamCreateArgs {
    /// Blueprint name (also used for filename stem).
    pub name: String,

    /// Team governance mode (autonomous|supervised).
    #[arg(long, value_enum, default_value_t = GovernanceModeArg::Autonomous)]
    pub mode: GovernanceModeArg,

    /// Optional human-readable description.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
}

#[derive(Debug, Args)]
pub struct TeamExportArgs {
    /// Blueprint name to export.
    pub name: String,

    /// Optional destination file path (prints to stdout when omitted).
    #[arg(short = 'o', long, value_name = "PATH")]
    pub output: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Coding CLI to spawn (e.g., claude, agy).
    #[arg(long, value_name = "CLI")]
    pub cli: String,

    /// Model name (e.g., sonnet, opus, gemini-4-neon-high).
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Reasoning effort level (none|low|medium|high|xhigh|max).
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<EffortLevel>,

    /// Agent role (lead|worker|verifier).
    #[arg(long, value_name = "ROLE")]
    pub role: Option<AgentRole>,

    /// Optional agent/workspace name (auto-generated when omitted).
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Permission mode for this agent; what holds without it depends on the CLI.
    ///
    /// claude: Relay sets no mode by itself. Without one a headless `claude` agent cannot edit
    /// files, because nobody is there to approve the edit. `accept-edits` lets it edit its
    /// workspace.
    ///
    /// agy: by default Relay confines a headless `agy` agent to its workspace. It can edit files
    /// there without this option, its terminal commands run in a sandbox without network access
    /// (except the verification command from relay.toml and what `[agents.agy] sandbox_exempt`
    /// names there), and `auto` is ignored with a warning in the log of `rlyd`. To turn the
    /// confinement off, set `confine = false` under `[agents.agy]` in relay.toml, or start `rlyd`
    /// with RLY_AGY_CONFINE=off in its environment; setting it for `rly run` has no effect.
    #[arg(long, value_name = "MODE", value_parser = ["accept-edits", "auto", "plan"])]
    pub permission_mode: Option<String>,

    /// Register workspace and agent without spawning the external CLI process.
    #[arg(long)]
    pub dry_run: bool,

    /// Initial prompt for the spawned agent.
    pub prompt: String,
}

#[derive(Debug, Args)]
pub struct AttachArgs {
    /// Managed agent ID to attach to.
    pub agent_id: String,

    /// Force native `--resume <session_id>` when a session ID is recorded.
    #[arg(long)]
    pub resume: bool,
}

#[derive(Debug, Args)]
#[command(after_help = format!("Keys:\n{}", crate::tui::KEYS_HELP))]
pub struct TuiArgs {
    /// Print one frame as plain text and exit (with `--json`: the snapshot behind it).
    #[arg(long)]
    pub snapshot: bool,

    /// Frame width for `--snapshot`.
    #[arg(long, value_name = "N", default_value_t = 120, requires = "snapshot",
          value_parser = clap::value_parser!(u16).range(1..=1000))]
    pub width: u16,

    /// Frame height for `--snapshot`.
    #[arg(long, value_name = "N", default_value_t = 40, requires = "snapshot",
          value_parser = clap::value_parser!(u16).range(1..=1000))]
    pub height: u16,

    /// Draw lines and symbols with ASCII characters only.
    #[arg(long)]
    pub ascii: bool,
}

#[derive(Debug, Args)]
pub struct UiArgs {
    /// Print the address without the operator token; the page then asks for it.
    #[arg(long)]
    pub no_token: bool,

    /// Also open the page in the default browser.
    ///
    /// On Linux it opens without the token, which other users could otherwise read from the
    /// browser's command line; the page then asks for it.
    #[arg(long)]
    pub open: bool,
}

#[derive(Debug, Args)]
pub struct HandoffArgs {
    /// Agent ID to hand off.
    pub agent_id: String,

    /// Optional handoff summary.
    #[arg(long, value_name = "SUMMARY")]
    pub summary: Option<String>,

    /// Optional pinned objective override.
    #[arg(long, value_name = "OBJECTIVE")]
    pub objective: Option<String>,

    /// Ruled-out dead-end paths (repeatable).
    #[arg(long = "ruled-out", value_name = "ITEM")]
    pub ruled_out: Vec<String>,

    /// Immediate next actions for the respawned agent (repeatable).
    #[arg(long = "next", value_name = "ITEM")]
    pub next: Vec<String>,

    /// Bypass supervised approval gating.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ComputeArgs {
    /// Agent ID whose compute profile should be switched/escalated.
    pub agent_id: String,

    /// Target CLI (e.g., claude, agy).
    #[arg(long, value_name = "CLI")]
    pub cli: String,

    /// Target model name.
    #[arg(long, value_name = "MODEL")]
    pub model: String,

    /// Target reasoning effort level (none|low|medium|high|xhigh|max). Without it the agent keeps
    /// the effort it has.
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<EffortLevel>,

    /// Optional summary explaining the compute switch.
    #[arg(long, value_name = "SUMMARY")]
    pub summary: Option<String>,

    /// Permission mode for this agent; what holds without it depends on the CLI.
    ///
    /// When it is left out, the agent gets the `permission_mode` of its entry in the team
    /// blueprint; without one there it keeps the mode it runs in now, if it has one.
    ///
    /// claude: Relay sets no mode by itself. Without one a headless `claude` agent cannot edit
    /// files, because nobody is there to approve the edit. `accept-edits` lets it edit its
    /// workspace. Give it when you switch an agent from `agy` to `claude`.
    ///
    /// agy: by default Relay confines a headless `agy` agent to its workspace. It can edit files
    /// there without this option, and `auto` is ignored with a warning in the log of `rlyd`. See
    /// `rly run --help`.
    #[arg(long, value_name = "MODE", value_parser = ["accept-edits", "auto", "plan"])]
    pub permission_mode: Option<String>,

    /// Bypass supervised approval gating.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: Option<ApprovalsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCommand {
    /// Approve a request: what it asks for is done at once.
    Approve(ApprovalIdArgs),

    /// Reject a request: nothing is done.
    Reject(ApprovalIdArgs),
}

#[derive(Debug, Args)]
pub struct ApprovalIdArgs {
    /// Approval id from `rly approvals`, or the start of it if only one begins like that.
    pub id: String,
}

#[derive(Debug, Args)]
pub struct BusArgs {
    #[command(subcommand)]
    pub command: BusCommand,
}

#[derive(Debug, Subcommand)]
pub enum BusCommand {
    /// Publish a message to a `rly-bus` channel (e.g., `#team-decisions` or `dm:worker-1`).
    Send(BusSendArgs),

    /// Read messages from `rly-bus`.
    Read(BusReadArgs),
}

#[derive(Debug, Args)]
pub struct BusSendArgs {
    /// Target channel (e.g., `#team-decisions`, `#handoffs`, `dm:worker-1`).
    pub channel: String,

    /// Message body.
    pub message: String,

    /// Sender agent identifier (defaults to `operator`; in an agent's session with a running
    /// `rlyd`, to that agent, which cannot send under another name).
    #[arg(long, value_name = "AGENT")]
    pub from: Option<String>,

    /// Pin this message (always true for `#team-decisions`).
    #[arg(long)]
    pub pin: bool,
}

#[derive(Debug, Args)]
pub struct BusReadArgs {
    /// Optional channel filter.
    #[arg(long, value_name = "CHANNEL")]
    pub channel: Option<String>,

    /// Optional message ULID cursor to read messages strictly after.
    #[arg(long, value_name = "ID")]
    pub since: Option<String>,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: McpCommand,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Run the newline-delimited JSON-RPC 2.0 MCP server over stdin/stdout.
    Serve(McpServeArgs),
}

#[derive(Debug, Args)]
pub struct McpServeArgs {
    /// Agent identifier for this MCP bridge session.
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Workspace identifier for this MCP bridge session.
    #[arg(long, value_name = "ID")]
    pub workspace: Option<String>,

    /// Agent role (lead|worker|verifier).
    #[arg(long, value_name = "ROLE")]
    pub role: Option<AgentRole>,
}

#[derive(Debug, Args)]
pub struct HookArgs {
    #[command(subcommand)]
    pub command: HookCommand,
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Query `rlyd` for soft-lease collisions, `#ast-alerts` and `#team-decisions` before an edit.
    ///
    /// By default a collision only warns: the edit goes ahead, and the model reads the alert
    /// together with the edit's result, not before it. Set `[semantic] block_on_collision = true`
    /// in relay.toml to block the edit instead; the model then gets the alert as the reason.
    ///
    /// Without a running `rlyd` the edit is always allowed.
    PreEdit(HookEditArgs),

    /// Refresh soft leases for a file that was just edited (silent; always succeeds).
    PostEdit(HookEditArgs),
}

/// Output format of `rly hook pre-edit`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum HookFormat {
    /// Plain context text.
    #[default]
    Text,
    /// Raw `HookPreEditResponse` JSON.
    Json,
    /// Claude Code hook output JSON.
    Claude,
    /// Antigravity hook output JSON.
    Agy,
}

#[derive(Debug, Args)]
pub struct HookEditArgs {
    /// Edited file path (defaults to the file named in the hook JSON on stdin).
    #[arg(long, value_name = "PATH")]
    pub file: Option<String>,

    /// Agent identifier invoking the edit (defaults to `RLY_AGENT_ID`).
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Workspace name or ID of the agent (defaults to `RLY_WORKSPACE_ID`).
    #[arg(long, value_name = "NAME")]
    pub workspace: Option<String>,

    /// Tool name invoking the edit (e.g., Edit, Write).
    #[arg(long, value_name = "NAME")]
    pub tool: Option<String>,

    /// Hook output format.
    #[arg(long, value_enum, default_value_t)]
    pub format: HookFormat,
}

// ---------------------------------------------------------------------------
// Slice 3 CLI argument definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Args)]
pub struct LeasesArgs {
    #[command(subcommand)]
    pub command: Option<LeasesCommand>,

    #[command(flatten)]
    pub filter: LeasesFilterArgs,
}

#[derive(Debug, Subcommand)]
pub enum LeasesCommand {
    /// List active soft leases (default).
    List(LeasesFilterArgs),

    /// Re-index one workspace file now and refresh its soft leases.
    Touch(LeasesTouchArgs),

    /// Release a workspace's soft leases.
    Release(LeasesReleaseArgs),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct LeasesFilterArgs {
    /// Only leases held by this workspace name or ID.
    #[arg(long, value_name = "NAME")]
    pub workspace: Option<String>,

    /// Only leases held by this agent.
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Only leases on this workspace-relative file.
    #[arg(long, value_name = "PATH")]
    pub file: Option<String>,
}

#[derive(Debug, Args)]
pub struct LeasesTouchArgs {
    /// Workspace name or ID whose file changed.
    pub workspace: String,

    /// Workspace-relative path, or absolute path inside the workspace.
    pub file: String,
}

#[derive(Debug, Args)]
pub struct LeasesReleaseArgs {
    /// Workspace name or ID whose leases are released.
    pub workspace: String,

    /// Release only the leases on this file.
    #[arg(long, value_name = "PATH")]
    pub file: Option<String>,
}

#[derive(Debug, Args)]
pub struct AlertsArgs {
    /// Only alerts delivered to this agent.
    #[arg(long, value_name = "ID")]
    pub agent: Option<String>,

    /// Only alerts after this alert ID.
    #[arg(long, value_name = "ID")]
    pub since: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_init_with_flags_and_global_repo() {
        let cli = Cli::try_parse_from([
            "rly",
            "--repo",
            "/tmp/my-repo",
            "init",
            "--verify-cmd",
            "cargo check",
            "--force",
            "--json",
        ])
        .expect("init should parse");

        assert_eq!(cli.repo, Some(PathBuf::from("/tmp/my-repo")));
        assert!(cli.json);
        match cli.command {
            Commands::Init(args) => {
                assert_eq!(args.verify_cmd.as_deref(), Some("cargo check"));
                assert!(args.force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_ws_create_all_options() {
        let cli = Cli::try_parse_from([
            "rly",
            "ws",
            "create",
            "worker-auth",
            "--agent",
            "agent-1",
            "--cli",
            "claude",
            "--model",
            "sonnet",
            "--effort",
            "xhigh",
            "--role",
            "verifier",
            "--json",
        ])
        .expect("ws create should parse");

        assert!(cli.json);
        match cli.command {
            Commands::Ws(WsArgs {
                command: WsCommand::Create(args),
            }) => {
                assert_eq!(args.name, "worker-auth");
                assert_eq!(args.agent.as_deref(), Some("agent-1"));
                assert_eq!(args.cli.as_deref(), Some("claude"));
                assert_eq!(args.model.as_deref(), Some("sonnet"));
                assert_eq!(args.effort, Some(EffortLevel::XHigh));
                assert_eq!(args.role, Some(AgentRole::Verifier));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_ws_list_and_env() {
        let list = Cli::try_parse_from(["rly", "ws", "list", "--json"]).expect("ws list");
        assert!(list.json);
        assert!(matches!(
            list.command,
            Commands::Ws(WsArgs {
                command: WsCommand::List
            })
        ));

        let env = Cli::try_parse_from(["rly", "ws", "env", "ws-good", "--repo", "C:\\repo"])
            .expect("ws env");
        assert!(!env.json);
        assert_eq!(env.repo, Some(PathBuf::from("C:\\repo")));
        match env.command {
            Commands::Ws(WsArgs {
                command: WsCommand::Env(args),
            }) => assert_eq!(args.name, "ws-good"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_checkpoint_flags() {
        let cli = Cli::try_parse_from([
            "rly",
            "checkpoint",
            "ws-good",
            "-m",
            "implement oauth pkce",
            "--ready",
            "--agent",
            "worker-1",
            "--cli",
            "agy",
            "--model",
            "gemini-3-pro",
            "--effort",
            "high",
            "--json",
        ])
        .expect("checkpoint should parse");

        assert!(cli.json);
        match cli.command {
            Commands::Checkpoint(args) => {
                assert_eq!(args.ws, "ws-good");
                assert_eq!(args.message, "implement oauth pkce");
                assert!(args.ready);
                assert_eq!(args.agent.as_deref(), Some("worker-1"));
                assert_eq!(args.cli.as_deref(), Some("agy"));
                assert_eq!(args.model.as_deref(), Some("gemini-3-pro"));
                assert_eq!(args.effort, Some(EffortLevel::High));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_checkpoint_requires_message() {
        let err = Cli::try_parse_from(["rly", "checkpoint", "ws-good"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn parse_rewind_and_fork() {
        let rw = Cli::try_parse_from(["rly", "rewind", "ws-a", "01JABC", "--json"])
            .expect("rewind should parse");
        assert!(rw.json);
        match rw.command {
            Commands::Rewind(args) => {
                assert_eq!(args.ws, "ws-a");
                assert_eq!(args.state_id, "01JABC");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let fk = Cli::try_parse_from([
            "rly",
            "fork",
            "ws-a",
            "ws-a-exp",
            "--agent",
            "exp-agent",
            "--cli",
            "claude",
        ])
        .expect("fork should parse");
        match fk.command {
            Commands::Fork(args) => {
                assert_eq!(args.ws, "ws-a");
                assert_eq!(args.new_name, "ws-a-exp");
                assert_eq!(args.agent.as_deref(), Some("exp-agent"));
                assert_eq!(args.cli.as_deref(), Some("claude"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_gate_log_and_promote() {
        let run = Cli::try_parse_from(["rly", "gate", "run", "--json"]).expect("gate run");
        assert!(run.json);
        assert!(matches!(
            run.command,
            Commands::Gate(GateArgs {
                command: GateCommand::Run(GateRunArgs {
                    forget_reverify: false
                })
            })
        ));
        assert!(matches!(
            parse(&["rly", "gate", "run", "--forget-reverify"]),
            Commands::Gate(GateArgs {
                command: GateCommand::Run(GateRunArgs {
                    forget_reverify: true
                })
            })
        ));

        let status = Cli::try_parse_from(["rly", "gate", "status"]).expect("gate status");
        assert!(matches!(
            status.command,
            Commands::Gate(GateArgs {
                command: GateCommand::Status
            })
        ));

        let log = Cli::try_parse_from(["rly", "log", "--ws", "ws-good", "--json"]).expect("log");
        assert!(log.json);
        match log.command {
            Commands::Log(args) => assert_eq!(args.ws.as_deref(), Some("ws-good")),
            other => panic!("unexpected command: {other:?}"),
        }

        let promote = Cli::try_parse_from([
            "rly",
            "promote",
            "--branch",
            "main",
            "--team",
            "relay-wave1",
            "--message",
            "feat: ship verified changes",
            "--ws",
            "ws-good",
            "--json",
        ])
        .expect("promote");
        assert!(promote.json);
        match promote.command {
            Commands::Promote(args) => {
                assert_eq!(args.branch.as_deref(), Some("main"));
                assert_eq!(args.team.as_deref(), Some("relay-wave1"));
                assert_eq!(args.message.as_deref(), Some("feat: ship verified changes"));
                assert_eq!(args.ws.as_deref(), Some("ws-good"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_sync_commands() {
        assert!(matches!(parse(&["rly", "sync"]), Commands::Sync));
        for (args, onto) in [
            (&["rly", "ws", "sync", "ws-a"][..], None),
            (&["rly", "ws", "sync", "ws-a", "--onto", "dev"], Some("dev")),
        ] {
            let Commands::Ws(WsArgs {
                command: WsCommand::Sync(sync),
            }) = parse(args)
            else {
                panic!("expected ws sync");
            };
            assert_eq!(sync.workspace, "ws-a");
            assert_eq!(sync.onto.as_deref(), onto);
        }
    }

    #[test]
    fn reject_invalid_effort_and_role() {
        let bad_effort =
            Cli::try_parse_from(["rly", "ws", "create", "w1", "--effort", "turbo"]).unwrap_err();
        assert_eq!(bad_effort.kind(), clap::error::ErrorKind::ValueValidation);

        let bad_role =
            Cli::try_parse_from(["rly", "ws", "create", "w1", "--role", "boss"]).unwrap_err();
        assert_eq!(bad_role.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn parse_slice2_up_daemon_and_team_commands() {
        let up = Cli::try_parse_from([
            "rly",
            "up",
            "--team",
            "feature-squad",
            "--port",
            "7600",
            "--foreground",
            "--dry-run",
        ])
        .expect("up");
        match up.command {
            Commands::Up(args) => {
                assert_eq!(args.team, "feature-squad");
                assert_eq!(args.port, 7600);
                assert!(args.foreground);
                assert!(args.dry_run);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let daemon_serve = Cli::try_parse_from([
            "rly",
            "daemon",
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "7555",
            "--team",
            "feature-squad",
        ])
        .expect("daemon serve");
        match daemon_serve.command {
            Commands::Daemon(DaemonArgs {
                command: DaemonCommand::Serve(args),
            }) => {
                assert_eq!(args.host, "127.0.0.1");
                assert_eq!(args.port, 7555);
                assert_eq!(args.team.as_deref(), Some("feature-squad"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let team_create = Cli::try_parse_from([
            "rly",
            "team",
            "create",
            "alpha-squad",
            "--mode",
            "supervised",
            "--description",
            "Supervised squad",
            "--json",
        ])
        .expect("team create");
        assert!(team_create.json);
        match team_create.command {
            Commands::Team(TeamArgs {
                command: TeamCommand::Create(args),
            }) => {
                assert_eq!(args.name, "alpha-squad");
                assert_eq!(args.mode, GovernanceModeArg::Supervised);
                assert_eq!(args.description.as_deref(), Some("Supervised squad"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let team_export = Cli::try_parse_from([
            "rly",
            "team",
            "export",
            "alpha-squad",
            "--output",
            "out.toml",
        ])
        .expect("team export");
        match team_export.command {
            Commands::Team(TeamArgs {
                command: TeamCommand::Export(args),
            }) => {
                assert_eq!(args.name, "alpha-squad");
                assert_eq!(args.output, Some(PathBuf::from("out.toml")));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_slice2_run_attach_handoff_compute_bus_mcp_hook() {
        let run = Cli::try_parse_from([
            "rly",
            "run",
            "--cli",
            "claude",
            "--model",
            "sonnet",
            "--effort",
            "high",
            "--role",
            "worker",
            "--name",
            "worker-api",
            "--dry-run",
            "Implement OAuth2",
        ])
        .expect("run");
        match run.command {
            Commands::Run(args) => {
                assert_eq!(args.cli, "claude");
                assert_eq!(args.model.as_deref(), Some("sonnet"));
                assert_eq!(args.effort, Some(EffortLevel::High));
                assert_eq!(args.role, Some(AgentRole::Worker));
                assert_eq!(args.name.as_deref(), Some("worker-api"));
                assert!(args.dry_run);
                assert_eq!(args.prompt, "Implement OAuth2");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let attach =
            Cli::try_parse_from(["rly", "attach", "worker-api", "--resume"]).expect("attach");
        match attach.command {
            Commands::Attach(args) => {
                assert_eq!(args.agent_id, "worker-api");
                assert!(args.resume);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let handoff = Cli::try_parse_from([
            "rly",
            "handoff",
            "worker-api",
            "--summary",
            "Context at 85%",
            "--objective",
            "Ship OAuth2",
            "--ruled-out",
            "Redis sessions",
            "--ruled-out",
            "Cookie fallback",
            "--next",
            "Fix PKCE test",
            "--force",
        ])
        .expect("handoff");
        match handoff.command {
            Commands::Handoff(args) => {
                assert_eq!(args.agent_id, "worker-api");
                assert_eq!(args.summary.as_deref(), Some("Context at 85%"));
                assert_eq!(args.objective.as_deref(), Some("Ship OAuth2"));
                assert_eq!(args.ruled_out, vec!["Redis sessions", "Cookie fallback"]);
                assert_eq!(args.next, vec!["Fix PKCE test"]);
                assert!(args.force);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let compute = Cli::try_parse_from([
            "rly",
            "compute",
            "worker-api",
            "--cli",
            "agy",
            "--model",
            "gemini-4-neon-high",
            "--effort",
            "max",
            "--summary",
            "Escalate race condition",
            "--force",
        ])
        .expect("compute");
        match compute.command {
            Commands::Compute(args) => {
                assert_eq!(args.agent_id, "worker-api");
                assert_eq!(args.cli, "agy");
                assert_eq!(args.model, "gemini-4-neon-high");
                assert_eq!(args.effort, Some(EffortLevel::Max));
                assert_eq!(args.summary.as_deref(), Some("Escalate race condition"));
                assert!(args.force);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let bus_send = Cli::try_parse_from([
            "rly",
            "bus",
            "send",
            "#team-decisions",
            "Use Zod v4",
            "--from",
            "lead",
            "--pin",
        ])
        .expect("bus send");
        match bus_send.command {
            Commands::Bus(BusArgs {
                command: BusCommand::Send(args),
            }) => {
                assert_eq!(args.channel, "#team-decisions");
                assert_eq!(args.message, "Use Zod v4");
                assert_eq!(args.from.as_deref(), Some("lead"));
                assert!(args.pin);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let bus_read = Cli::try_parse_from([
            "rly",
            "bus",
            "read",
            "--channel",
            "#team-decisions",
            "--since",
            "01J000",
        ])
        .expect("bus read");
        match bus_read.command {
            Commands::Bus(BusArgs {
                command: BusCommand::Read(args),
            }) => {
                assert_eq!(args.channel.as_deref(), Some("#team-decisions"));
                assert_eq!(args.since.as_deref(), Some("01J000"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let mcp = Cli::try_parse_from([
            "rly",
            "mcp",
            "serve",
            "--agent",
            "lead-1",
            "--workspace",
            "ws-lead",
            "--role",
            "lead",
        ])
        .expect("mcp serve");
        match mcp.command {
            Commands::Mcp(McpArgs {
                command: McpCommand::Serve(args),
            }) => {
                assert_eq!(args.agent.as_deref(), Some("lead-1"));
                assert_eq!(args.workspace.as_deref(), Some("ws-lead"));
                assert_eq!(args.role, Some(AgentRole::Lead));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let hook = Cli::try_parse_from([
            "rly",
            "hook",
            "pre-edit",
            "--file",
            "src/lib.rs",
            "--agent",
            "worker-1",
            "--tool",
            "Edit",
        ])
        .expect("hook pre-edit");
        match hook.command {
            Commands::Hook(HookArgs {
                command: HookCommand::PreEdit(args),
            }) => {
                assert_eq!(args.file.as_deref(), Some("src/lib.rs"));
                assert_eq!(args.agent.as_deref(), Some("worker-1"));
                assert_eq!(args.tool.as_deref(), Some("Edit"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn run_takes_an_opt_in_permission_mode() {
        let mode = |args: &[&str]| match parse(args) {
            Commands::Run(run) => run.permission_mode,
            other => panic!("unexpected command {other:?}"),
        };
        assert_eq!(mode(&["rly", "run", "--cli", "claude", "x"]), None);
        let with_mode = |mode| {
            [
                "rly",
                "run",
                "--cli",
                "claude",
                "--permission-mode",
                mode,
                "x",
            ]
        };
        assert_eq!(
            mode(&with_mode("accept-edits")).as_deref(),
            Some("accept-edits")
        );
        assert!(Cli::try_parse_from(with_mode("bypassPermissions")).is_err());

        let help = Cli::try_parse_from(["rly", "run", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            help.contains("a headless `claude` agent cannot edit files"),
            "{help}"
        );
        let opt_out = format!("start `rlyd` with {}=off", rly_runtime::AGY_CONFINE_ENV);
        assert!(
            help.contains("confines a headless `agy` agent") && help.contains(&opt_out),
            "{help}"
        );
    }

    #[test]
    fn compute_takes_the_permission_modes_of_run() {
        let compute = |mode: Option<&'static str>| {
            let mut args = vec!["rly", "compute", "w", "--cli", "claude", "--model", "m"];
            args.extend(mode.iter().flat_map(|mode| ["--permission-mode", *mode]));
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Commands::Compute(compute) => compute.permission_mode,
                other => panic!("unexpected command {other:?}"),
            })
        };
        assert_eq!(compute(None).unwrap(), None);
        for mode in ["accept-edits", "auto", "plan"] {
            assert_eq!(compute(Some(mode)).unwrap().as_deref(), Some(mode));
        }
        assert!(compute(Some("bypassPermissions")).is_err());
    }

    #[test]
    fn tui_flags_and_their_defaults() {
        let tui = |args: &[&str]| match parse(args) {
            Commands::Tui(tui) => (tui.snapshot, tui.width, tui.height, tui.ascii),
            other => panic!("unexpected command {other:?}"),
        };
        assert_eq!(tui(&["rly", "tui"]), (false, 120, 40, false));
        assert_eq!(tui(&["rly", "tui", "--ascii"]), (false, 120, 40, true));
        assert_eq!(
            tui(&[
                "rly",
                "tui",
                "--snapshot",
                "--width",
                "80",
                "--height",
                "24"
            ]),
            (true, 80, 24, false)
        );
        for bad in [
            &["rly", "tui", "--width", "80"][..],
            &["rly", "tui", "--snapshot", "--height", "0"],
            &["rly", "tui", "--snapshot", "--width", "1001"],
        ] {
            assert!(Cli::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ui_flags() {
        let ui = |args: &[&str]| match parse(args) {
            Commands::Ui(ui) => (ui.no_token, ui.open),
            other => panic!("unexpected command {other:?}"),
        };
        assert_eq!(ui(&["rly", "ui"]), (false, false));
        assert_eq!(ui(&["rly", "ui", "--no-token", "--open"]), (true, true));
    }

    #[test]
    fn help_lists_the_tui_keys() {
        for args in [&["rly", "--help"][..], &["rly", "tui", "--help"]] {
            let help = Cli::try_parse_from(args).unwrap_err().to_string();
            assert!(help.contains("hand off the selected agent"), "{help}");
        }
    }

    #[test]
    fn pre_edit_help_explains_warn_and_block_modes() {
        let help = Cli::try_parse_from(["rly", "hook", "pre-edit", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("together with the edit's result"), "{help}");
        assert!(help.contains("block_on_collision = true"), "{help}");
    }

    #[test]
    fn compute_help_says_that_the_effort_stays_without_the_option() {
        let help = Cli::try_parse_from(["rly", "compute", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            help.contains("Without it the agent keeps the effort"),
            "{help}"
        );
    }

    fn parse(args: &[&str]) -> Commands {
        Cli::try_parse_from(args)
            .unwrap_or_else(|e| panic!("{args:?} should parse: {e}"))
            .command
    }

    #[test]
    fn parse_slice3_leases_commands() {
        let Commands::Leases(args) = parse(&["rly", "leases", "--json", "--agent", "worker-auth"])
        else {
            panic!("expected leases");
        };
        assert!(args.command.is_none());
        assert_eq!(args.filter.agent.as_deref(), Some("worker-auth"));

        let Commands::Leases(args) = parse(&[
            "rly",
            "leases",
            "list",
            "--workspace",
            "ws-a",
            "--agent",
            "a",
            "--file",
            "src/x.ts",
        ]) else {
            panic!("expected leases list");
        };
        let Some(LeasesCommand::List(filter)) = args.command else {
            panic!("expected list");
        };
        assert_eq!(filter.workspace.as_deref(), Some("ws-a"));
        assert_eq!(filter.agent.as_deref(), Some("a"));
        assert_eq!(filter.file.as_deref(), Some("src/x.ts"));

        let Commands::Leases(args) = parse(&["rly", "leases", "touch", "ws-a", "src/x.ts"]) else {
            panic!("expected leases touch");
        };
        let Some(LeasesCommand::Touch(touch)) = args.command else {
            panic!("expected touch");
        };
        assert_eq!(
            (touch.workspace.as_str(), touch.file.as_str()),
            ("ws-a", "src/x.ts")
        );

        let Commands::Leases(args) =
            parse(&["rly", "leases", "release", "ws-a", "--file", "src/x.ts"])
        else {
            panic!("expected leases release");
        };
        let Some(LeasesCommand::Release(release)) = args.command else {
            panic!("expected release");
        };
        assert_eq!(release.workspace, "ws-a");
        assert_eq!(release.file.as_deref(), Some("src/x.ts"));

        assert!(Cli::try_parse_from(["rly", "leases", "touch", "ws-a"]).is_err());
        assert!(Cli::try_parse_from(["rly", "leases", "release"]).is_err());
    }

    /// `KNOWN-LIMITS.md` 3.3.
    #[test]
    fn init_help_says_what_happens_to_what_the_command_leaves_running() {
        let help = Cli::try_parse_from(["rly", "init", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            help.contains("leaves running is stopped when its shell exits"),
            "{help}"
        );
    }

    #[test]
    fn parse_approvals() {
        let Commands::Approvals(args) = parse(&["rly", "approvals", "--json"]) else {
            panic!("expected approvals");
        };
        assert!(args.command.is_none());

        let Commands::Approvals(args) = parse(&["rly", "approvals", "approve", "01J"]) else {
            panic!("expected approvals");
        };
        assert!(matches!(args.command, Some(ApprovalsCommand::Approve(a)) if a.id == "01J"));
        let Commands::Approvals(args) = parse(&["rly", "approvals", "reject", "01J"]) else {
            panic!("expected approvals");
        };
        assert!(matches!(args.command, Some(ApprovalsCommand::Reject(a)) if a.id == "01J"));
        assert!(Cli::try_parse_from(["rly", "approvals", "approve"]).is_err());
    }

    #[test]
    fn parse_slice3_alerts_and_gate_heal() {
        let Commands::Alerts(args) = parse(&[
            "rly", "alerts", "--agent", "worker-b", "--since", "01J", "--json",
        ]) else {
            panic!("expected alerts");
        };
        assert_eq!(args.agent.as_deref(), Some("worker-b"));
        assert_eq!(args.since.as_deref(), Some("01J"));

        assert!(matches!(
            parse(&["rly", "gate", "heal", "--json"]),
            Commands::Gate(GateArgs {
                command: GateCommand::Heal
            })
        ));
    }

    #[test]
    fn parse_slice3_hook_formats_and_post_edit() {
        let Commands::Hook(HookArgs {
            command: HookCommand::PreEdit(args),
        }) = parse(&["rly", "hook", "pre-edit", "--workspace", "ws-a"])
        else {
            panic!("expected pre-edit");
        };
        assert_eq!(args.format, HookFormat::Text);
        assert_eq!(args.workspace.as_deref(), Some("ws-a"));

        for (name, expected) in [
            ("text", HookFormat::Text),
            ("json", HookFormat::Json),
            ("claude", HookFormat::Claude),
            ("agy", HookFormat::Agy),
        ] {
            let Commands::Hook(HookArgs {
                command: HookCommand::PostEdit(args),
            }) = parse(&[
                "rly",
                "hook",
                "post-edit",
                "--file",
                "a.rs",
                "--format",
                name,
            ])
            else {
                panic!("expected post-edit");
            };
            assert_eq!(args.format, expected);
            assert_eq!(args.file.as_deref(), Some("a.rs"));
        }
        assert!(Cli::try_parse_from(["rly", "hook", "pre-edit", "--format", "xml"]).is_err());
    }
}
