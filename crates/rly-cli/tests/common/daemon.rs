//! A real `rlyd` process (`rly daemon serve --port 0`) and its `/ws` event stream.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::StatusCode;
use rly_core::{
    daemon_lock_path, BusSendRequest, DaemonEvent, DaemonLockInfo, HealthResponse, JsonRpcRequest,
    JsonRpcResponse, ENV_OPERATOR_DIR, ROUTE_BUS_SEND, ROUTE_HEALTH, ROUTE_RPC,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

use super::operator::try_operator_lock;
use super::{rly_bin, run_rly_ok};

/// How much of the daemon's log a failed test prints.
const LOG_LINES_SHOWN: usize = 60;

/// Killed on drop, so a failing test never leaves a daemon behind.
pub struct Daemon {
    root: PathBuf,
    child: Option<Child>,
    log_dir: TempDir,
    /// `RLY_OPERATOR_DIR` of this daemon, unless the test gave it another.
    _operator_dir: TempDir,
    /// `.relay/daemon.json`: the agent token, which `rly mcp` and `rly hook` use.
    pub agent: DaemonLockInfo,
    /// The file it names: the operator token, which `rly` commands, the TUI and the page use.
    pub operator: DaemonLockInfo,
    pub http: reqwest::Client,
}

impl Daemon {
    pub async fn start(root: &Path) -> Self {
        Self::start_with_env(root, &[]).await
    }

    pub async fn start_with_env(root: &Path, envs: &[(&str, &OsStr)]) -> Self {
        // Outside the repository, so the log never dirties the tree under test.
        let log_dir = tempfile::tempdir().expect("daemon log dir");
        let log = File::create(log_dir.path().join("rlyd.log")).expect("daemon log file");
        let operator_dir = tempfile::tempdir().expect("operator dir");

        let mut cmd = Command::new(rly_bin());
        cmd.arg("--repo")
            .arg(root)
            .args(["daemon", "serve", "--port", "0"])
            .current_dir(root)
            .env(ENV_OPERATOR_DIR, operator_dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().expect("clone log handle")))
            .stderr(Stdio::from(log));
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let child = cmd.spawn().expect("spawn `rly daemon serve`");
        let pid = child.id();

        let unknown = DaemonLockInfo {
            pid,
            host: String::new(),
            port: 0,
            token: String::new(),
            repo_root: root.to_path_buf(),
            started_at_ms: 0,
            version: String::new(),
            operator_lock: None,
        };
        let mut daemon = Self {
            root: root.to_path_buf(),
            child: Some(child),
            log_dir,
            _operator_dir: operator_dir,
            agent: unknown.clone(),
            operator: unknown,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("http client"),
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = daemon
                .child
                .as_mut()
                .expect("daemon child")
                .try_wait()
                .expect("try_wait")
            {
                panic!("daemon exited early with {status}\n{}", daemon.log());
            }
            let info = fs::read_to_string(daemon_lock_path(root))
                .ok()
                .and_then(|raw| serde_json::from_str::<DaemonLockInfo>(&raw).ok())
                .filter(|info| info.pid == pid);
            if let Some(info) = info {
                let url = format!("{}{ROUTE_HEALTH}", info.base_url());
                if let Ok(resp) = daemon.http.get(&url).send().await {
                    if resp.json::<HealthResponse>().await.is_ok() {
                        if let Some(operator) = try_operator_lock(&info) {
                            daemon.agent = info;
                            daemon.operator = operator;
                            return daemon;
                        }
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not come up with both credentials\n{}",
                daemon.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.operator.base_url())
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.log_dir.path().join("rlyd.log")).unwrap_or_default()
    }

    /// GET with the operator token.
    pub async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(self.url(path))
            .bearer_auth(&self.operator.token)
            .send()
            .await
            .unwrap_or_else(|e| panic!("GET {path}: {e}\n{}", self.log()))
    }

    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> T {
        decode("GET", path, self.get(path).await).await
    }

    /// POST with the operator token.
    pub async fn post<B: Serialize>(&self, path: &str, body: &B) -> reqwest::Response {
        self.http
            .post(self.url(path))
            .bearer_auth(&self.operator.token)
            .json(body)
            .send()
            .await
            .unwrap_or_else(|e| panic!("POST {path}: {e}\n{}", self.log()))
    }

    pub async fn post_json<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> T {
        decode("POST", path, self.post(path, body).await).await
    }

    pub async fn rpc(&self, method: &str, params: serde_json::Value) -> JsonRpcResponse {
        self.post_json(
            ROUTE_RPC,
            &JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: serde_json::json!(1),
                method: method.to_string(),
                params,
            },
        )
        .await
    }

    /// `rly daemon stop`, then wait for the process to exit.
    pub fn stop(mut self) {
        run_rly_ok(&self.root, &["daemon", "stop"]);
        let mut child = self.child.take().expect("daemon child");
        let deadline = Instant::now() + Duration::from_secs(15);
        while child.try_wait().expect("try_wait").is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "daemon did not exit after `rly daemon stop`\n{}",
                    self.log()
                );
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            !daemon_lock_path(&self.root).exists(),
            "daemon.json must be removed by `rly daemon stop`"
        );
    }

    /// Kill the process hard: no shutdown path runs.
    pub fn kill(mut self) {
        let mut child = self.child.take().expect("daemon child");
        child.kill().expect("kill daemon");
        child.wait().expect("reap daemon");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // A failed test says what the daemon logged, whichever assertion it was.
        if std::thread::panicking() {
            let log = self.log();
            let lines: Vec<&str> = log.lines().collect();
            let last = &lines[lines.len().saturating_sub(LOG_LINES_SHOWN)..];
            eprintln!(
                "--- rlyd.log, the last {} of {} lines ---\n{}\n--- end of rlyd.log ---",
                last.len(),
                lines.len(),
                last.join("\n")
            );
        }
    }
}

async fn decode<T: DeserializeOwned>(method: &str, path: &str, resp: reqwest::Response) -> T {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert_eq!(status, StatusCode::OK, "{method} {path}: {body}");
    serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("{method} {path}: cannot decode ({e}):\n{body}"))
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const SYNC_CHANNEL: &str = "#qa-sync";

/// Subscriber on the daemon's `/ws`.
pub struct Events {
    socket: Socket,
}

impl Events {
    /// Connect. The daemon subscribes before it answers, so the first event sent afterwards
    /// arrives: it is sent here once and waited for, which fails if that stops being so.
    pub async fn connect(daemon: &Daemon) -> Self {
        let mut request = daemon
            .operator
            .ws_url()
            .into_client_request()
            .expect("ws url");
        request.headers_mut().insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", daemon.operator.token)).expect("header"),
        );
        let (socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("connect /ws");
        let mut events = Self { socket };

        let resp = daemon
            .post(
                ROUTE_BUS_SEND,
                &BusSendRequest {
                    channel: SYNC_CHANNEL.to_string(),
                    body: "sync".to_string(),
                    from_agent: Some("qa".to_string()),
                    state_node_id: None,
                    pinned: false,
                },
            )
            .await;
        assert_eq!(resp.status(), StatusCode::OK, "bus send");
        events
            .until("the first event after connecting", |event| {
                matches!(event, DaemonEvent::BusMessage { message } if message.channel == SYNC_CHANNEL)
            })
            .await;
        events
    }

    async fn next(&mut self) -> Option<DaemonEvent> {
        while let Some(frame) = self.socket.next().await {
            if let Message::Text(text) = frame.expect("ws frame") {
                return Some(
                    serde_json::from_str(&text)
                        .unwrap_or_else(|e| panic!("undecodable event ({e}): {text}")),
                );
            }
        }
        None
    }

    /// Every event up to and including the first that matches, which is last in the result.
    pub async fn until<F>(&mut self, what: &str, mut matches: F) -> Vec<DaemonEvent>
    where
        F: FnMut(&DaemonEvent) -> bool,
    {
        let mut seen = Vec::new();
        let found = tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(event) = self.next().await {
                let done = matches(&event);
                seen.push(event);
                if done {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(found, "no {what} event on /ws; saw: {seen:#?}");
        seen
    }
}
