use std::path::PathBuf;

use clap::Parser;
use rly_core::{find_repo_root, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT};
use rly_daemon::{run_daemon_forever, DaemonConfig};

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
}

#[tokio::main]
async fn main() {
    let args = DaemonCli::parse();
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
    };

    if let Err(err) = run_daemon_forever(config).await {
        eprintln!("rlyd error: {err}");
        std::process::exit(1);
    }
}
