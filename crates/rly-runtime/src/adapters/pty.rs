use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child as PtyChild, CommandBuilder, MasterPty, PtySize};
use rly_core::{
    AdapterMode, AgentAdapter, CommandSpec, Result, RlyError, SpawnConfig, StreamEvent,
    ENV_AGENT_TOKEN,
};

#[derive(Debug, Default, Clone)]
pub struct GenericPtyAdapter;

impl AgentAdapter for GenericPtyAdapter {
    fn cli_name(&self) -> &str {
        "pty"
    }

    fn mode(&self) -> AdapterMode {
        AdapterMode::InteractivePty
    }

    fn build_command(&self, config: &SpawnConfig) -> Result<CommandSpec> {
        let program = if let Some(override_bin) = &config.cli_binary_override {
            override_bin.to_string_lossy().into_owned()
        } else {
            let cli = config.compute.cli.trim();
            if !cli.is_empty() && cli != "pty" && cli != "manual" {
                cli.to_string()
            } else {
                default_interactive_shell()
            }
        };

        let mut args = config.extra_args.clone();
        if let Some(resume_id) = &config.resume_session_id {
            if !resume_id.trim().is_empty()
                && matches!(
                    config.compute.cli.trim().to_ascii_lowercase().as_str(),
                    "claude" | "claude-code" | "agy" | "antigravity"
                )
                && !args.iter().any(|a| a == "--resume")
            {
                args.push("--resume".to_string());
                args.push(resume_id.clone());
            }
        }

        let mut env = config.env.clone();
        env.entry("RLY_AGENT_ID".to_string())
            .or_insert_with(|| config.agent_id.clone());
        env.entry("RLY_WORKSPACE_ID".to_string())
            .or_insert_with(|| config.workspace_id.clone());
        env.entry("RLY_AGENT_ROLE".to_string())
            .or_insert_with(|| config.role.to_string());

        super::add_agent_token(&mut env, config);

        Ok(CommandSpec {
            program,
            args,
            cwd: config.workspace_path.clone(),
            env,
        })
    }

    fn parse_stream_line(&self, line: &str) -> Option<StreamEvent> {
        let cleaned = line.trim_end_matches(['\r', '\n']);
        if cleaned.is_empty() {
            return None;
        }
        Some(StreamEvent::AssistantText {
            text: cleaned.to_string(),
            is_delta: true,
        })
    }

    fn format_user_turn(&self, prompt: &str) -> Result<String> {
        if prompt.ends_with('\n') {
            Ok(prompt.to_string())
        } else {
            Ok(format!("{prompt}\n"))
        }
    }
}

fn default_interactive_shell() -> String {
    #[cfg(windows)]
    {
        "powershell.exe".to_string()
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
    }
}

/// Interactive pseudo-terminal session backed by `portable-pty` (ConPTY on Windows, POSIX PTY on Unix).
pub struct PtySession {
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Box<dyn PtyChild + Send + Sync>,
    rx: Receiver<Vec<u8>>,
    reader_thread: Option<JoinHandle<()>>,
    pid: Option<u32>,
    terminated: bool,
}

impl PtySession {
    pub fn spawn(spec: &CommandSpec, cols: u16, rows: u16) -> Result<Self> {
        if spec.program.trim().is_empty() {
            return Err(RlyError::Runtime(
                "cannot spawn PtySession with empty program".to_string(),
            ));
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| RlyError::Runtime(format!("failed to open PTY: {err}")))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        cmd.args(&spec.args);
        if !spec.cwd.as_os_str().is_empty() {
            cmd.cwd(&spec.cwd);
        }
        // A daemon started from an agent's shell has that agent's token: not for its children.
        cmd.env_remove(ENV_AGENT_TOKEN);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        let child = pair.slave.spawn_command(cmd).map_err(|err| {
            RlyError::Runtime(format!(
                "failed to spawn PTY command `{}`: {err}",
                spec.program
            ))
        })?;
        let pid = child.process_id();

        // Drop the slave handle so EOF is observed cleanly when the child exits.
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| RlyError::Runtime(format!("failed to clone PTY reader: {err}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|err| RlyError::Runtime(format!("failed to take PTY writer: {err}")))?;

        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            master: Some(pair.master),
            writer: Some(writer),
            child,
            rx,
            reader_thread: Some(reader_thread),
            pid,
            terminated: false,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let Some(master) = self.master.as_ref() else {
            return Err(RlyError::Runtime(
                "PTY session already terminated".to_string(),
            ));
        };
        master
            .resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| RlyError::Runtime(format!("failed to resize PTY: {err}")))
    }

    pub fn write_input(&mut self, data: &[u8]) -> Result<()> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(RlyError::Runtime(
                "PTY session writer is closed".to_string(),
            ));
        };
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    pub fn read_output(&mut self, timeout_ms: u64) -> Result<String> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut collected = Vec::new();

        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.rx.recv_timeout(remaining) {
                Ok(chunk) => {
                    collected.extend_from_slice(&chunk);
                    while let Ok(more) = self.rx.try_recv() {
                        collected.extend_from_slice(&more);
                    }
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        Ok(String::from_utf8_lossy(&collected).into_owned())
    }

    pub fn terminate(&mut self) -> Result<()> {
        if self.terminated {
            return Ok(());
        }
        self.terminated = true;

        let _ = self.child.kill();
        let _ = self.child.wait();

        // Drop writer & master PTY so the reader thread unblocks with EOF.
        self.writer.take();
        self.master.take();

        if let Some(handle) = self.reader_thread.take() {
            // Detach or join quickly; dropping master unblocks ConPTY/POSIX readers.
            let _ = handle;
        }
        Ok(())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}
