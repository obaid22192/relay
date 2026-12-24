mod browser;
mod cli;
mod commands;
mod format;
mod tui;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::Cli;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            // Coding CLIs treat exit code 2 (clap's usage error) from a hook as "block the edit",
            // so a malformed `rly hook` call must still fail open.
            if err.use_stderr() && is_hook_invocation(std::env::args().skip(1)) {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            err.exit()
        }
    };
    match commands::dispatch(cli).await {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Whether the raw arguments invoke `rly hook pre-edit|post-edit`.
fn is_hook_invocation(args: impl Iterator<Item = String>) -> bool {
    let args: Vec<String> = args.collect();
    args.windows(2)
        .any(|w| w[0] == "hook" && matches!(w[1].as_str(), "pre-edit" | "post-edit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_edit_hook_invocations_fail_open_on_usage_errors() {
        let check = |line: &str| is_hook_invocation(line.split(' ').map(ToString::to_string));
        assert!(check("hook pre-edit --format future"));
        assert!(check("--repo /r hook post-edit --bogus"));
        assert!(!check("hook"));
        assert!(!check("gate hook"));
    }
}
