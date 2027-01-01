use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use crate::error::RlyError;

/// Generate a new lexicographically sortable ULID string.
///
/// Ids made by one process are strictly increasing, also within one millisecond (a plain
/// `Ulid::new()` orders those at random). Readers that ask for "everything after id X"
/// (`since_id` on the bus and on alerts) depend on this, or they would skip a message
/// written in the same millisecond as the last one they saw.
pub fn new_ulid() -> String {
    use std::sync::{Mutex, OnceLock, PoisonError};
    static GENERATOR: OnceLock<Mutex<ulid::Generator>> = OnceLock::new();
    let mut generator = GENERATOR
        .get_or_init(|| Mutex::new(ulid::Generator::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // `generate` fails only when the random part overflows within one millisecond.
    generator
        .generate()
        .unwrap_or_else(|_| ulid::Ulid::new())
        .to_string()
}

/// Current UTC epoch timestamp in milliseconds.
pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Lead,
    Worker,
    Verifier,
}

impl fmt::Display for AgentRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentRole::Lead => write!(f, "lead"),
            AgentRole::Worker => write!(f, "worker"),
            AgentRole::Verifier => write!(f, "verifier"),
        }
    }
}

impl FromStr for AgentRole {
    type Err = RlyError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lead" => Ok(AgentRole::Lead),
            "worker" => Ok(AgentRole::Worker),
            "verifier" => Ok(AgentRole::Verifier),
            other => Err(RlyError::InvalidArgument(format!(
                "unknown agent role `{other}` (expected lead|worker|verifier)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    None,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh", alias = "x_high")]
    XHigh,
    Max,
}

impl fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EffortLevel::None => write!(f, "none"),
            EffortLevel::Low => write!(f, "low"),
            EffortLevel::Medium => write!(f, "medium"),
            EffortLevel::High => write!(f, "high"),
            EffortLevel::XHigh => write!(f, "xhigh"),
            EffortLevel::Max => write!(f, "max"),
        }
    }
}

impl FromStr for EffortLevel {
    type Err = RlyError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(EffortLevel::None),
            "low" => Ok(EffortLevel::Low),
            "medium" => Ok(EffortLevel::Medium),
            "high" => Ok(EffortLevel::High),
            "xhigh" | "x_high" => Ok(EffortLevel::XHigh),
            "max" => Ok(EffortLevel::Max),
            other => Err(RlyError::InvalidArgument(format!(
                "unknown effort level `{other}` (expected none|low|medium|high|xhigh|max)"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeProfile {
    pub cli: String,
    pub model: String,
    pub effort: EffortLevel,
}

impl Default for ComputeProfile {
    fn default() -> Self {
        Self {
            cli: "manual".to_string(),
            model: "default".to_string(),
            effort: EffortLevel::Medium,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolRef {
    pub file_path: String,
    pub symbol_name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictDetail {
    pub file_path: String,
    pub message: String,
    pub conflict_markers: Option<String>,
}

/// One path that differs between two trees ([`GitPlumbing::changed_entries`]). A side that
/// does not have the path has mode `000000` and an id of zeros.
///
/// [`GitPlumbing::changed_entries`]: crate::traits::GitPlumbing::changed_entries
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedEntry {
    pub path: String,
    /// Git's mode as six octal digits: `100644`, `100755`, `120000` (a link), `160000` (a
    /// submodule), `000000` (not there).
    pub old_mode: String,
    pub new_mode: String,
    pub old_id: String,
    pub new_id: String,
}

impl ChangedEntry {
    /// The link mode of Git.
    pub const LINK_MODE: &'static str = "120000";

    pub fn is_link_on_either_side(&self) -> bool {
        self.old_mode == Self::LINK_MODE || self.new_mode == Self::LINK_MODE
    }

    /// Same content, other mode.
    pub fn is_mode_change_only(&self) -> bool {
        self.old_id == self.new_id && self.old_mode != self.new_mode
    }
}

/// The last re-verification for one promote target (`GateStatus::reverifications`): the states
/// of a refused promote, verified again on top of what the target has now. Its verdict is not
/// the stored verification of any state, so it is shown on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReverificationNote {
    /// The branch the promote was for.
    pub target_branch: String,
    /// The states that were verified again, oldest first.
    pub state_ids: Vec<String>,
    pub passed: bool,
    /// One line: the command's result, or why it did not run.
    pub summary: String,
    pub finished_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub blamed_workspace_id: Option<String>,
    pub blamed_state_id: Option<String>,
    pub conflicts: Vec<ConflictDetail>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "report", rename_all = "snake_case")]
pub enum VerificationState {
    Unverified,
    Queued,
    Integrated(VerificationReport),
    Conflict(VerificationReport),
    Failed(VerificationReport),
}

impl VerificationReport {
    /// A copy whose `stdout` and `stderr` keep only their last `max_bytes` bytes (cut on a
    /// character boundary, prefixed with a truncation note). List routes use this so that a
    /// dashboard poll does not carry megabytes of build output.
    pub fn truncated(&self, max_bytes: usize) -> Self {
        let mut out = self.clone();
        out.stdout = tail_bytes(&self.stdout, max_bytes);
        out.stderr = tail_bytes(&self.stderr, max_bytes);
        out
    }
}

fn tail_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[... {} earlier bytes omitted ...]\n{}",
        start,
        &text[start..]
    )
}

impl VerificationState {
    /// See [`VerificationReport::truncated`].
    pub fn with_truncated_report(&self, max_bytes: usize) -> Self {
        match self {
            VerificationState::Integrated(r) => {
                VerificationState::Integrated(r.truncated(max_bytes))
            }
            VerificationState::Conflict(r) => VerificationState::Conflict(r.truncated(max_bytes)),
            VerificationState::Failed(r) => VerificationState::Failed(r.truncated(max_bytes)),
            other => other.clone(),
        }
    }

    pub fn status_label(&self) -> &'static str {
        match self {
            VerificationState::Unverified => "UNVERIFIED",
            VerificationState::Queued => "QUEUED",
            VerificationState::Integrated(_) => "VERIFIED_INTEGRATED",
            VerificationState::Conflict(_) => "CONFLICT",
            VerificationState::Failed(_) => "FAILED",
        }
    }

    pub fn is_integrated(&self) -> bool {
        matches!(self, VerificationState::Integrated(_))
    }

    pub fn is_pending_gate(&self) -> bool {
        matches!(
            self,
            VerificationState::Unverified | VerificationState::Queued
        )
    }

    pub fn report(&self) -> Option<&VerificationReport> {
        match self {
            VerificationState::Integrated(r)
            | VerificationState::Conflict(r)
            | VerificationState::Failed(r) => Some(r),
            VerificationState::Unverified | VerificationState::Queued => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateNode {
    pub id: String,
    pub git_tree_sha: String,
    pub parents: Vec<String>,
    pub workspace_id: String,
    pub agent_id: String,
    pub role: AgentRole,
    pub compute: ComputeProfile,
    pub timestamp_ms: u64,
    pub intent: String,
    pub handoff_id: Option<String>,
    pub ready_for_gate: bool,
    pub touched_symbols: Vec<SymbolRef>,
    pub verification: VerificationState,
}

impl StateNode {
    /// A copy for list routes; see [`VerificationReport::truncated`].
    pub fn with_truncated_report(&self, max_bytes: usize) -> Self {
        let mut out = self.clone();
        out.verification = self.verification.with_truncated_report(max_bytes);
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffBrief {
    pub id: String,
    pub agent_id: String,
    pub anchored_state_id: String,
    pub pinned_objective: String,
    pub verified_progress: Vec<String>,
    pub pinned_decisions: Vec<String>,
    pub ruled_out_paths: Vec<String>,
    pub next_actions: Vec<String>,
    pub token_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: String,
    pub channel: String,
    pub from_agent: String,
    pub state_node_id: String,
    pub pinned: bool,
    pub body: String,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticLease {
    pub id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub file_path: String,
    pub symbol_name: String,
    /// `SymbolKind::as_str()` of the leased symbol; empty for whole-file (`*`) leases.
    #[serde(default)]
    pub symbol_kind: String,
    pub acquired_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationRunRecord {
    pub id: String,
    pub state_node_id: String,
    pub workspace_id: String,
    pub base_tree_sha: String,
    pub merged_tree_sha: Option<String>,
    pub status: String,
    pub report: VerificationReport,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDriverKind {
    #[serde(rename = "windows_refs", alias = "windows_re_fs")]
    WindowsReFs,
    WindowsNtfsFallback,
    #[serde(rename = "macos_apfs", alias = "mac_os_apfs")]
    MacOsApfs,
    LinuxReflink,
    PortableFallback,
}

impl fmt::Display for WorkspaceDriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkspaceDriverKind::WindowsReFs => write!(f, "windows_refs"),
            WorkspaceDriverKind::WindowsNtfsFallback => write!(f, "windows_ntfs_fallback"),
            WorkspaceDriverKind::MacOsApfs => write!(f, "macos_apfs"),
            WorkspaceDriverKind::LinuxReflink => write!(f, "linux_reflink"),
            WorkspaceDriverKind::PortableFallback => write!(f, "portable_fallback"),
        }
    }
}

impl FromStr for WorkspaceDriverKind {
    type Err = RlyError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "windows_refs" => Ok(WorkspaceDriverKind::WindowsReFs),
            "windows_ntfs_fallback" => Ok(WorkspaceDriverKind::WindowsNtfsFallback),
            "macos_apfs" => Ok(WorkspaceDriverKind::MacOsApfs),
            "linux_reflink" => Ok(WorkspaceDriverKind::LinuxReflink),
            "portable_fallback" => Ok(WorkspaceDriverKind::PortableFallback),
            other => Err(RlyError::InvalidArgument(format!(
                "unknown workspace driver kind `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    Active,
    Forked,
    Archived,
}

impl fmt::Display for WorkspaceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkspaceStatus::Active => write!(f, "active"),
            WorkspaceStatus::Forked => write!(f, "forked"),
            WorkspaceStatus::Archived => write!(f, "archived"),
        }
    }
}

impl FromStr for WorkspaceStatus {
    type Err = RlyError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(WorkspaceStatus::Active),
            "forked" => Ok(WorkspaceStatus::Forked),
            "archived" => Ok(WorkspaceStatus::Archived),
            other => Err(RlyError::InvalidArgument(format!(
                "unknown workspace status `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub agent_id: String,
    pub role: AgentRole,
    pub compute: ComputeProfile,
    pub base_tree_sha: String,
    pub head_state_id: Option<String>,
    pub port_offset: u16,
    pub driver_kind: WorkspaceDriverKind,
    pub status: WorkspaceStatus,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEnv {
    pub workspace_id: String,
    pub port_offset: u16,
    pub vars: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationConfig {
    #[serde(default)]
    pub command: String,
    #[serde(default = "default_verification_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_parallel_verifiers")]
    pub max_parallel_verifiers: usize,
    /// `[verification] sandbox = "auto" | "off"`.
    #[serde(default)]
    pub sandbox: GateSandbox,
}

/// Whether the Shadow Gate confines the verification command (`KNOWN-LIMITS.md` 6.1 a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateSandbox {
    /// Confined where Relay can: on Windows the command runs at low integrity, so it cannot
    /// read the operator folder nor write outside the shadow workspace and the folders Relay
    /// opens for it. Elsewhere it runs as the user.
    #[default]
    Auto,
    /// As the user, everywhere. For a command that must write under the user profile.
    Off,
}

fn default_verification_timeout_secs() -> u64 {
    300
}

fn default_max_parallel_verifiers() -> usize {
    1
}

impl Default for VerificationConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            timeout_secs: default_verification_timeout_secs(),
            max_parallel_verifiers: default_max_parallel_verifiers(),
            sandbox: GateSandbox::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    #[serde(default)]
    pub copy_ignored: Vec<String>,
    #[serde(default)]
    pub link_dependencies: Vec<String>,
    #[serde(default = "default_port_offset_base")]
    pub port_offset_base: u16,
    #[serde(default = "default_port_offset_step")]
    pub port_offset_step: u16,
    #[serde(default)]
    pub shared_cache_env: BTreeMap<String, String>,
}

fn default_port_offset_base() -> u16 {
    100
}

fn default_port_offset_step() -> u16 {
    100
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            copy_ignored: Vec::new(),
            link_dependencies: Vec::new(),
            port_offset_base: default_port_offset_base(),
            port_offset_step: default_port_offset_step(),
            shared_cache_env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitConfig {
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default = "default_ref_prefix")]
    pub ref_prefix: String,
}

fn default_ref_prefix() -> String {
    "refs/relay".to_string()
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            default_branch: None,
            ref_prefix: default_ref_prefix(),
        }
    }
}

/// `[semantic]` — Tier-1 soft-lease engine (Tree-sitter index + `notify` watcher) settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticConfig {
    /// Master switch for the workspace watcher, soft leases, and `#ast-alerts`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Quiet window before a burst of filesystem events is re-indexed.
    #[serde(default = "default_watch_debounce_ms")]
    pub watch_debounce_ms: u64,
    /// When true, `rly hook pre-edit` answers `allow = false` on a collision (hard block).
    /// Default false: soft leases warn, they never block.
    #[serde(default)]
    pub block_on_collision: bool,
}

fn default_true() -> bool {
    true
}

fn default_watch_debounce_ms() -> u64 {
    250
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            watch_debounce_ms: default_watch_debounce_ms(),
            block_on_collision: false,
        }
    }
}

/// `[gate]` — automated Shadow Gate trigger & closed-loop self-heal settings (`rlyd` only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateAutomationConfig {
    /// Run the Shadow Queue automatically whenever `rlyd` records a `ready_for_gate` checkpoint.
    #[serde(default = "default_true")]
    pub auto_run: bool,
    /// Route diagnostics of quarantined candidates back to the offending worker.
    #[serde(default = "default_true")]
    pub self_heal: bool,
    /// Consecutive failed attempts before the loop stops and escalates to the Lead.
    #[serde(default = "default_max_self_heal_attempts")]
    pub max_self_heal_attempts: u32,
}

fn default_max_self_heal_attempts() -> u32 {
    3
}

impl Default for GateAutomationConfig {
    fn default() -> Self {
        Self {
            auto_run: true,
            self_heal: true,
            max_self_heal_attempts: default_max_self_heal_attempts(),
        }
    }
}

/// `[telemetry]` — context-window sizes for CLIs/models that do not report their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryConfig {
    /// Used when the CLI reports no window and no `context_windows` entry matches.
    #[serde(default = "default_context_window_tokens")]
    pub default_context_window: u64,
    /// Context window in tokens keyed by model id or model-id prefix
    /// (e.g. `"claude-opus" = 200000`). The longest matching key wins; matching is
    /// case-insensitive.
    #[serde(default)]
    pub context_windows: BTreeMap<String, u64>,
}

fn default_context_window_tokens() -> u64 {
    crate::runtime::DEFAULT_CONTEXT_WINDOW
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            default_context_window: default_context_window_tokens(),
            context_windows: BTreeMap::new(),
        }
    }
}

impl TelemetryConfig {
    /// Resolve the context window for `model`: a non-zero window `reported` by the CLI wins,
    /// then the longest `context_windows` key that equals or prefixes `model`, then
    /// `default_context_window`.
    pub fn resolve_context_window(&self, model: &str, reported: Option<u64>) -> u64 {
        if let Some(window) = reported.filter(|w| *w > 0) {
            return window;
        }
        let model = model.trim().to_ascii_lowercase();
        self.context_windows
            .iter()
            .filter(|(key, window)| {
                **window > 0
                    && !key.trim().is_empty()
                    && model.starts_with(&key.trim().to_ascii_lowercase())
            })
            .max_by_key(|(key, _)| key.trim().len())
            .map(|(_, window)| *window)
            .unwrap_or(self.default_context_window)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayConfig {
    #[serde(default)]
    pub verification: VerificationConfig,
    #[serde(default)]
    pub workspace: WorkspaceConfig,
    #[serde(default)]
    pub git: GitConfig,
    #[serde(default)]
    pub semantic: SemanticConfig,
    #[serde(default)]
    pub gate: GateAutomationConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub team: TeamLimitsConfig,
    #[serde(default)]
    pub agents: AgentsConfig,
}

/// `[agents]` — settings for one agent CLI each.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsConfig {
    #[serde(default)]
    pub agy: AgyConfig,
    /// `guard = [".cursor", "plugins.json"]`: more file or folder names that an agent must not
    /// plant in a subfolder of its workspace, besides the agent-configuration names Relay
    /// knows (`KNOWN-LIMITS.md` 6.4). One path component each, compared without case.
    #[serde(default)]
    pub guard: Vec<String>,
}

/// `[agents.agy]` — how Relay confines headless `agy` agents (`KNOWN-LIMITS.md` 6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyConfig {
    /// `false`: Relay does not confine `agy` agents to their workspace, as with
    /// `RLY_AGY_CONFINE=off` in the daemon's environment. They then write wherever `agy` lets
    /// them, the main checkout included.
    #[serde(default = "default_true")]
    pub confine: bool,
    /// Commands a confined agent may run outside its terminal sandbox, besides the
    /// verification command: each exactly as written here. One with a wildcard, a pipe, a chain
    /// or another shell operator cannot be named by a rule and is left out, with a warning.
    #[serde(default)]
    pub sandbox_exempt: Vec<String>,
}

impl Default for AgyConfig {
    fn default() -> Self {
        Self {
            confine: true,
            sandbox_exempt: Vec::new(),
        }
    }
}

/// `[team]` — limits on what agents start by themselves (`rlyd` only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamLimitsConfig {
    /// With this many agents running, a spawn that an agent asks for waits for the operator, in
    /// every team mode. `0`: no limit. What the operator starts is never held.
    #[serde(default = "default_max_agents")]
    pub max_agents: u32,
}

fn default_max_agents() -> u32 {
    8
}

impl Default for TeamLimitsConfig {
    fn default() -> Self {
        Self {
            max_agents: default_max_agents(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GovernanceMode {
    Autonomous,
    Supervised,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextPolicy {
    pub warn_at: f32,
    pub compact_at: f32,
    pub strategy: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub mode: GovernanceMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamAgentSpec {
    pub name: String,
    pub role: AgentRole,
    pub cli: String,
    pub default_model: String,
    pub default_effort: EffortLevel,
    #[serde(default)]
    pub can_spawn: bool,
    #[serde(default)]
    pub can_adjust_compute: bool,
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub context_policy: Option<ContextPolicy>,
    /// Opt-in permission mode for this agent's CLI (`accept-edits`, `auto` or `plan`), the
    /// same values as `rly run --permission-mode`. `None` passes no mode: a headless
    /// `claude` agent then cannot edit files, and an `agy` agent runs confined to its workspace
    /// (Relay sets `accept-edits` in its session settings; `auto` is not passed to `agy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamBlueprint {
    pub team: TeamMeta,
    #[serde(default)]
    pub agents: Vec<TeamAgentSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeTreeOutcome {
    Clean {
        tree_sha: String,
    },
    Conflict {
        conflicts: Vec<ConflictDetail>,
        raw_output: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCandidateResult {
    pub state_node_id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub state: VerificationState,
    pub shadow_tree_sha: Option<String>,
    /// `Some(target branch)` when this result is a re-verification asked for by a refused
    /// promote (the exact tree promote would commit, judged against that branch) rather than
    /// a queued checkpoint. Such a verdict says nothing about the worker of `workspace_id`:
    /// the daemon must not prompt that worker or count it toward a self-heal loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverify_target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRunOutcome {
    pub processed: Vec<GateCandidateResult>,
    pub shadow_main_tree_sha: String,
    /// What this run did not judge because the gate itself ended in an error there, while it
    /// reached a verdict on something else. None of it is a verdict: the states stay queued. A
    /// run that reaches no verdict at all ends in the error itself, not in this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<GateRunFailure>,
}

/// One thing a gate run could not judge, and why. See [`GateRunOutcome::not_run`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRunFailure {
    /// The queued state. `None`: the re-verification that a refused promote asked for.
    pub state_node_id: Option<String>,
    pub workspace_id: Option<String>,
    pub error: String,
}

impl GateRunOutcome {
    /// One line on what the run could not judge, for a log or a status. `None` if there is
    /// nothing of the kind.
    pub fn not_run_summary(&self) -> Option<String> {
        let first = self.not_run.first()?;
        let what = match &first.state_node_id {
            Some(id) => format!("state {id}"),
            None => "the re-verification for a promote".to_string(),
        };
        let more = match self.not_run.len() {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        Some(format!(
            "the Shadow Gate could not run {what}{more}: {}",
            first.error
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateStatus {
    pub shadow_main_tree_sha: Option<String>,
    pub shadow_workspace_path: PathBuf,
    pub queued_nodes: Vec<StateNode>,
    pub integrated_nodes: Vec<StateNode>,
    pub failed_nodes: Vec<StateNode>,
    pub conflict_nodes: Vec<StateNode>,
    /// Why `queued_nodes` have no verdict, if the last run ended in an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_error: Option<GateRunError>,
    /// Work that Relay promoted to a branch and that shadow-main does not build on, each with
    /// the reason, as the last sync of an idle shadow-main found it: the branch is gone or was
    /// rewritten, or the work conflicts with the checked-out branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadow_base_notes: Vec<String>,
    /// The last re-verification per promote target, by branch name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverifications: Vec<ReverificationNote>,
}

/// A gate run that ended in an error instead of verdicts. It says nothing about the states' code.
/// Only `rlyd` keeps it, in memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRunError {
    pub error: String,
    /// The states it left queued, in queue order. Empty if it did not get as far as the queue.
    pub state_ids: Vec<String>,
    /// Runs in a row that ended in an error, this one included.
    pub attempts: u32,
    pub failed_at_ms: u64,
    /// When `rlyd` tries again by itself. `None` without `[gate] auto_run`.
    #[serde(default)]
    pub next_attempt_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteRequest {
    pub target_branch: Option<String>,
    pub team_blueprint: Option<String>,
    pub commit_message: Option<String>,
    pub workspace_id: Option<String>,
    /// Promote refuses a tree that changes Relay's own configuration
    /// ([`is_relay_config_path`](crate::config::is_relay_config_path)) compared with the target
    /// branch, with [`RlyError::PromoteConfigChange`](crate::RlyError), unless this is set
    /// (`KNOWN-LIMITS.md` 2.17). `rly promote --allow-config-change` sets it.
    #[serde(default)]
    pub allow_config_change: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteResult {
    pub commit_sha: String,
    pub branch: String,
    pub tree_sha: String,
    pub promoted_state_ids: Vec<String>,
    pub trailers: Vec<(String, String)>,
}

#[cfg(test)]
mod ulid_tests {
    use super::new_ulid;

    #[test]
    fn ids_from_one_process_are_strictly_increasing() {
        let ids: Vec<String> = (0..20_000).map(|_| new_ulid()).collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn ids_from_several_threads_are_unique_and_ordered_per_thread() {
        let threads: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(|| (0..5_000).map(|_| new_ulid()).collect::<Vec<_>>()))
            .collect();
        let mut all = Vec::new();
        for thread in threads {
            let ids = thread.join().unwrap();
            assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
            all.extend(ids);
        }
        let count = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), count);
    }
}
