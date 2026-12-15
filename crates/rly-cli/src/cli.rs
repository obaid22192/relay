use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use rly_core::{AgentRole, EffortLevel};

/// Relay (`rly`) — Verification-gated multi-agent VCS & Shadow Gate CLI.
#[derive(Debug, Parser)]
#[command(
    name = "rly",
    version,
    about = "Relay (rly): AgentVCS, isolated workspaces, and Sequential Speculative Shadow Gate",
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

    /// Create, list, or inspect isolated agent workspaces.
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
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Verification command to write into relay.toml (`verification.command`).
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

    /// Print deterministic isolation and shared-cache environment variables for a workspace.
    Env(WsEnvArgs),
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
    Run,

    /// Show current shadow-main state and queued/integrated/failed/conflicted nodes.
    Status,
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
                command: GateCommand::Run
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
    fn reject_invalid_effort_and_role() {
        let bad_effort =
            Cli::try_parse_from(["rly", "ws", "create", "w1", "--effort", "turbo"]).unwrap_err();
        assert_eq!(bad_effort.kind(), clap::error::ErrorKind::ValueValidation);

        let bad_role =
            Cli::try_parse_from(["rly", "ws", "create", "w1", "--role", "boss"]).unwrap_err();
        assert_eq!(bad_role.kind(), clap::error::ErrorKind::ValueValidation);
    }
}
