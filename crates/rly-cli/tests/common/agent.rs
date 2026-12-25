//! A running agent with a mock CLI, so that a test holds the agent's own token. The daemon hands
//! it to the agent's process and to nobody else (`rly_core::auth`, Wave 7): the mock writes down
//! what it finds in its environment.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rly_core::{AdapterMode, AgentRole, DaemonLockInfo, SpawnAgentRequest, ROUTE_AGENTS_SPAWN};

use super::create_stdin_recording_mock_cli;
use super::exe::take_any_argument;

/// Where the mock that records its stdin in `stdin_log` puts its token.
pub fn token_file(stdin_log: &Path) -> PathBuf {
    let mut name = OsString::from(stdin_log);
    name.push(".token");
    PathBuf::from(name)
}

/// The token of the mock agent whose stdin log this is, as soon as it has written it.
pub async fn token_of(stdin_log: &Path) -> String {
    let file = token_file(stdin_log);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let token = fs::read_to_string(&file).unwrap_or_default();
        if token.trim().len() >= 32 {
            return token.trim().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "the mock never wrote its token to {}",
            file.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Spawn `name` as the operator, on a mock `claude` in `mocks`, and return the agent's token.
/// The mock must outlive the daemon: a handoff starts it again.
pub async fn running_agent(
    operator: &DaemonLockInfo,
    mocks: &Path,
    name: &str,
    role: AgentRole,
    workspace: Option<&str>,
) -> String {
    let args_log = mocks.join(format!("{name}.args"));
    let stdin_log = mocks.join(format!("{name}.stdin"));
    let mock = create_stdin_recording_mock_cli(mocks, name, "claude", &args_log, &stdin_log);
    let request = SpawnAgentRequest {
        name: name.to_string(),
        role: Some(role),
        cli: "claude".to_string(),
        model: Some("sonnet".to_string()),
        effort: None,
        mode: AdapterMode::StructuredStream,
        prompt: None,
        workspace_name: workspace.map(str::to_string),
        cli_binary_override: Some(take_any_argument(mock, &args_log)),
        extra_args: Vec::new(),
        env: Default::default(),
        dry_run: false,
    };
    let response = reqwest::Client::new()
        .post(format!("{}{ROUTE_AGENTS_SPAWN}", operator.base_url()))
        .bearer_auth(&operator.token)
        .json(&request)
        .send()
        .await
        .expect("spawn request");
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "spawn of `{name}`: {status} {body}");
    token_of(&stdin_log).await
}
