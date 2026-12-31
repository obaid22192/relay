use std::io::IsTerminal;
use std::path::PathBuf;

use clap::Parser;
use rly_core::{find_repo_root, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT, ENV_AGENT_TOKEN};
use rly_daemon::{run_daemon_forever, DaemonConfig};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "rlyd", version, about = "Relay (rly) background daemon")]
struct DaemonCli {
    #[arg(long, value_name = "PATH")]
    repo: Option<PathBuf>,

    #[arg(long, default_value = DEFAULT_DAEMON_HOST)]
    host: String,

    #[arg(long, default_value_t = DEFAULT_DAEMON_PORT)]
    port: u16,

    #[arg(long, value_name = "NAME")]
    team: Option<String>,

    /// Run daemon in the foreground (default behavior).
    #[arg(long, default_value_t = true)]
    foreground: bool,
}

fn main() {
    // Set if an agent's shell started this. What `rlyd` starts must not act as that agent.
    std::env::remove_var(ENV_AGENT_TOKEN);
    run();
}

#[tokio::main]
async fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        // No colour codes in `.relay/rlyd.log`, where `rly up` sends this.
        .with_ansi(std::io::stdout().is_terminal())
        .try_init();

    let args = DaemonCli::parse();
    let _ = args.foreground;
    let start = args
        .repo
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let repo_root = match find_repo_root(&start) {
        Ok(root) => root,
        Err(err) => {
            eprintln!("rlyd error: {err}");
            std::process::exit(1);
        }
    };

    let config = DaemonConfig {
        repo_root,
        host: args.host,
        port: args.port,
        team: args.team,
        operator_dir: None,
    };

    if let Err(err) = run_daemon_forever(config).await {
        eprintln!("rlyd error: {err}");
        std::process::exit(1);
    }
}
