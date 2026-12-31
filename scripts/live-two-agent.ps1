<#
.SYNOPSIS
    Opt-in live two-agent exit-criteria verification for Relay (Wave 4).
    NEVER part of `cargo test`. Spends real model tokens.

.DESCRIPTION
    Copies `rly.exe` and `rlyd.exe` out of target\debug into a temporary bin folder
    (so running live processes never lock Cargo's build artifacts), creates temporary
    Rust fixture repos, and runs two real-CLI scenarios against a real `rlyd`:

      Scenario 1 (two real workers editing coupled symbols):
        - `worker-auth` (claude) edits `src/auth/session.rs` and acquires soft leases.
        - `worker-checkout` edits the coupled `src/checkout.rs`: soft-lease alerts must be
          recorded for BOTH and, for claude workers, reach the model (checked in the
          session transcript).
        - A broken ready checkpoint fails the Shadow Gate automatically, the diagnostic
          reaches the live offending worker, the worker fixes it and the queue goes green.

      Scenario 2 (self-heal turn that changes nothing, then Exhausted):
        - A worker without edit permission finishes a self-heal turn without changing files:
          no checkpoint may appear and the loop stays open.
        - A second failure exceeds `max_self_heal_attempts`: `Exhausted`, with an
          escalation DM to the Lead.

    Workers are `claude` by default. `-CheckoutCli agy` runs `worker-checkout` on
    Antigravity instead (needs `agy` AI credits).

    Everything it starts is stopped in a `finally` block; it kills only processes that
    descend from its own daemons. Prints a PASS/FAIL line per assertion and leaves the
    temp repos in place (paths in the output).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\live-two-agent.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\live-two-agent.ps1 -CheckoutCli agy
#>
[CmdletBinding()]
param(
    [string]$TargetDir = "",
    [ValidateSet("claude", "agy")]
    [string]$CheckoutCli = "claude",
    [string]$ClaudeModel = "haiku",
    [string]$AgyModel = "gemini-4-neon-low",
    [int]$TurnTimeoutSec = 180
)

# Version 1.0, not Latest: a failed wait yields $null, and reading a property of it must end in a
# FAIL line, not abort the run.
Set-StrictMode -Version 1.0
$ErrorActionPreference = "Stop"

# Workers must not attach to the agent session or terminal pane that launched this script.
Get-ChildItem Env: | Where-Object {
    $_.Name -match '^(CLAUDECODE|CLAUDE_EFFORT|CLAUDE_PID|HERDR_.*)$' -or
    $_.Name -match '^CLAUDE_CODE_(CHILD|SESSION|MESSAGING|ENTRYPOINT|EXECPATH)'
} | ForEach-Object { Remove-Item "Env:$($_.Name)" }

$CheckoutModel = if ($CheckoutCli -eq "agy") { $AgyModel } else { $ClaudeModel }

$script:RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($TargetDir)) {
    $TargetDir = Join-Path $script:RepoRoot "target\debug"
}

$script:PassCount = 0
$script:FailCount = 0
$script:Assertions = New-Object System.Collections.Generic.List[object]
$script:StartedDaemons = New-Object System.Collections.Generic.List[object]

function Assert-Check {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][bool]$Condition,
        [string]$Detail = ""
    )
    if ($Condition) {
        $script:PassCount++
        $line = "[PASS] $Name"
        if ($Detail) { $line += " - $Detail" }
        Write-Host $line -ForegroundColor Green
    } else {
        $script:FailCount++
        $line = "[FAIL] $Name"
        if ($Detail) { $line += " - $Detail" }
        Write-Host $line -ForegroundColor Red
    }
    $script:Assertions.Add([pscustomobject]@{
        Name   = $Name
        Passed = $Condition
        Detail = $Detail
    })
}

function Invoke-Git {
    param(
        [Parameter(Mandatory = $true)][string]$WorkDir,
        [Parameter(Mandatory = $true)][string[]]$GitArgs
    )
    Push-Location $WorkDir
    # git writes warnings to stderr; only the exit code means failure.
    $ErrorActionPreference = "Continue"
    try {
        $out = & git -c core.longpaths=true @GitArgs 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "git $($GitArgs -join ' ') failed ($LASTEXITCODE): $($out -join "`n")"
        }
        return ($out -join "`n")
    } finally {
        Pop-Location
    }
}

function Write-Utf8NoBom {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $Content, $utf8)
}

function New-RustSessionRepo {
    param(
        [Parameter(Mandatory = $true)][string]$RepoPath,
        [Parameter(Mandatory = $true)][string]$VerifyCommand,
        [Parameter(Mandatory = $true)][int]$MaxSelfHealAttempts,
        [Parameter(Mandatory = $true)][string]$TeamName
    )
    New-Item -ItemType Directory -Path $RepoPath -Force | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("init") | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("symbolic-ref", "HEAD", "refs/heads/main") | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("config", "user.name", "Relay Live QA") | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("config", "user.email", "qa-live@relay.local") | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("config", "core.longpaths", "true") | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("config", "core.autocrlf", "false") | Out-Null

    Write-Utf8NoBom -Path (Join-Path $RepoPath ".gitignore") -Content @"
/target/
.relay_check.rmeta
*.rmeta
.relay/workspaces/
.relay/shadow/
.relay/indexes/
.relay/runtime/
.relay/relay.db
.relay/relay.db-wal
.relay/relay.db-shm
.relay/daemon.json
!.relay/teams/
!.relay/teams/*.toml
"@

    Write-Utf8NoBom -Path (Join-Path $RepoPath "Cargo.toml") -Content @"
[package]
name = "relay_live_fixture"
version = "0.1.0"
edition = "2021"
"@

    Write-Utf8NoBom -Path (Join-Path $RepoPath "src\auth\mod.rs") -Content "pub mod session;`n"

    Write-Utf8NoBom -Path (Join-Path $RepoPath "src\auth\session.rs") -Content @"
pub struct UserSession {
    pub user_id: String,
    pub token: String,
}

pub fn verify_session(session: &UserSession) -> bool {
    !session.user_id.is_empty() && session.token.starts_with("tok_")
}
"@

    Write-Utf8NoBom -Path (Join-Path $RepoPath "src\checkout.rs") -Content @"
use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents)
}
"@

    Write-Utf8NoBom -Path (Join-Path $RepoPath "src\lib.rs") -Content @"
pub mod auth;
pub mod checkout;

pub fn health_check() -> bool {
    let session = auth::session::UserSession {
        user_id: "u1".to_string(),
        token: "tok_ok".to_string(),
    };
    checkout::process_checkout(&session, 100).is_ok()
}
"@

    $escapedCmd = $VerifyCommand.Replace('\', '\\').Replace('"', '\"')
    Write-Utf8NoBom -Path (Join-Path $RepoPath "relay.toml") -Content @"
[verification]
command = "$escapedCmd"
timeout_secs = 60
max_parallel_verifiers = 1

[semantic]
enabled = true
watch_debounce_ms = 150
block_on_collision = false

[gate]
auto_run = true
self_heal = true
max_self_heal_attempts = $MaxSelfHealAttempts

[telemetry]
default_context_window = 200000

[telemetry.context_windows]
"gemini-4" = 1000000
"@

    Write-Utf8NoBom -Path (Join-Path $RepoPath ".relay\teams\$TeamName.toml") -Content @"
[team]
name = "$TeamName"
description = "Wave 4 live exit-criteria squad"
mode = "autonomous"

[[agents]]
name = "lead-architect"
role = "lead"
cli = "claude"
default_model = "$ClaudeModel"
default_effort = "low"
can_spawn = true
can_adjust_compute = true
persistent = true

[[agents]]
name = "worker-auth"
role = "worker"
cli = "claude"
default_model = "$ClaudeModel"
default_effort = "low"
can_spawn = false
can_adjust_compute = false
persistent = false

[agents.context_policy]
warn_at = 0.75
compact_at = 0.90
strategy = "manual"

[[agents]]
name = "worker-checkout"
role = "worker"
cli = "$CheckoutCli"
default_model = "$CheckoutModel"
default_effort = "low"
can_spawn = false
can_adjust_compute = false
persistent = false

[agents.context_policy]
warn_at = 0.75
compact_at = 0.90
strategy = "manual"
"@

    Invoke-Git -WorkDir $RepoPath -GitArgs @("add", "-A") | Out-Null
    Invoke-Git -WorkDir $RepoPath -GitArgs @("commit", "-m", "chore: initial live fixture") | Out-Null
}

function Start-CopiedDaemon {
    param(
        [Parameter(Mandatory = $true)][string]$RlydExe,
        [Parameter(Mandatory = $true)][string]$RlyExe,
        [Parameter(Mandatory = $true)][string]$RepoPath,
        [Parameter(Mandatory = $true)][string]$LogPrefix
    )
    $stdoutLog = Join-Path $RepoPath "$LogPrefix.stdout.log"
    $stderrLog = Join-Path $RepoPath "$LogPrefix.stderr.log"

    $env:RLY_BIN = $RlyExe
    $proc = Start-Process -FilePath $RlydExe `
        -ArgumentList @("--repo", $RepoPath, "--port", "0") `
        -WorkingDirectory $RepoPath `
        -RedirectStandardOutput $stdoutLog `
        -RedirectStandardError $stderrLog `
        -WindowStyle Hidden `
        -PassThru

    $lockPath = Join-Path $RepoPath ".relay\daemon.json"
    $deadline = (Get-Date).AddSeconds(20)
    $lock = $null
    while ((Get-Date) -lt $deadline) {
        if ($proc.HasExited) {
            $errText = if (Test-Path $stderrLog) { Get-Content $stderrLog -Raw } else { "" }
            throw "rlyd exited early (code=$($proc.ExitCode)): $errText"
        }
        if (Test-Path -LiteralPath $lockPath) {
            try {
                $parsed = Get-Content -LiteralPath $lockPath -Raw | ConvertFrom-Json
                if ([int]$parsed.pid -eq $proc.Id) {
                    $healthUrl = "http://$($parsed.host):$($parsed.port)/health"
                    $h = Invoke-RestMethod -Uri $healthUrl -Method Get -TimeoutSec 2
                    if ([int]$h.pid -eq $proc.Id) {
                        # daemon.json holds the shared token and names the operator's file.
                        $operator = Get-Content -LiteralPath $parsed.operator_lock -Raw -ErrorAction Stop | ConvertFrom-Json
                        $lock = $parsed
                        break
                    }
                }
            } catch {
                # Retry until healthy
            }
        }
        Start-Sleep -Milliseconds 100
    }
    if ($null -eq $lock) {
        try { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue } catch {}
        throw "Timed out waiting for rlyd (pid=$($proc.Id)) on $RepoPath"
    }

    $entry = [pscustomobject]@{
        RepoPath  = $RepoPath
        Process   = $proc
        Pid       = $proc.Id
        BaseUrl   = "http://$($lock.host):$($lock.port)"
        Token     = $lock.token
        OperatorToken = $operator.token
        RlyExe    = $RlyExe
        Stopped   = $false
        Started   = $proc.StartTime
        StdoutLog = $stdoutLog
        StderrLog = $stderrLog
    }
    $script:StartedDaemons.Add($entry)
    return $entry
}

# Processes descending from the daemon: its agents, their MCP bridges and verifiers.
function Get-DaemonDescendants {
    param([Parameter(Mandatory = $true)]$Daemon)
    $all = @(Get-CimInstance Win32_Process)
    $since = $Daemon.Started.AddSeconds(-2)
    $found = New-Object System.Collections.Generic.List[object]
    $frontier = @([uint32]$Daemon.Pid)
    while ($frontier.Count -gt 0) {
        $next = @($all | Where-Object {
                $frontier -contains $_.ParentProcessId -and $_.CreationDate -ge $since -and $_.Name -ne "conhost.exe"
            })
        foreach ($p in $next) { $found.Add($p) }
        $frontier = @($next | ForEach-Object { $_.ProcessId })
    }
    return $found
}

function Stop-CopiedDaemon {
    param([Parameter(Mandatory = $true)]$Daemon)
    if ($Daemon.Stopped) { return }
    $Daemon.Stopped = $true
    $children = @(Get-DaemonDescendants -Daemon $Daemon)
    try {
        & $Daemon.RlyExe --repo $Daemon.RepoPath daemon stop | Out-Null
    } catch {
        # Best effort API stop
    }
    $deadline = (Get-Date).AddSeconds(12)
    while ((Get-Date) -lt $deadline) {
        if ($Daemon.Process.HasExited) { break }
        Start-Sleep -Milliseconds 100
    }
    $exitedCleanly = $Daemon.Process.HasExited
    if (-not $exitedCleanly) {
        try { Stop-Process -Id $Daemon.Pid -Force -ErrorAction SilentlyContinue } catch {}
    }
    Start-Sleep -Seconds 2
    $alive = @($children | Where-Object {
            $now = Get-CimInstance Win32_Process -Filter "ProcessId=$($_.ProcessId)"
            $null -ne $now -and $now.CreationDate -eq $_.CreationDate
        })
    Assert-Check -Name "Daemon pid=$($Daemon.Pid) stopped and left no process behind" `
        -Condition ($exitedCleanly -and $alive.Count -eq 0) `
        -Detail ("children_tracked=$($children.Count) still_alive=" + (($alive | ForEach-Object { "$($_.Name):$($_.ProcessId)" }) -join ","))
    foreach ($p in $alive) {
        try { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue } catch {}
    }
}

function Invoke-DaemonApi {
    param(
        [Parameter(Mandatory = $true)]$Daemon,
        [Parameter(Mandatory = $true)][string]$Method,
        [Parameter(Mandatory = $true)][string]$Path,
        $Body = $null,
        # Routes the shared token of daemon.json does not open (spawn, teams/up, prompt, and
        # everything that writes as an agent, such as checkpoints).
        [switch]$Operator
    )
    $token = if ($Operator) { $Daemon.OperatorToken } else { $Daemon.Token }
    $headers = @{ Authorization = "Bearer $token" }
    $uri = "$($Daemon.BaseUrl)$Path"
    if ($null -ne $Body) {
        $json = $Body | ConvertTo-Json -Depth 12 -Compress
        $response = Invoke-RestMethod -Uri $uri -Method $Method -Headers $headers -ContentType "application/json; charset=utf-8" -Body $json -TimeoutSec 60
    } else {
        $response = Invoke-RestMethod -Uri $uri -Method $Method -Headers $headers -TimeoutSec 60
    }
    # Invoke-RestMethod emits a JSON array as one object; returning the variable enumerates it,
    # so that callers' @(...) and Where-Object see the elements.
    return $response
}

function Wait-Until {
    param(
        [Parameter(Mandatory = $true)][scriptblock]$Condition,
        [int]$TimeoutSec = 120,
        [int]$PollMs = 500
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        $result = & $Condition
        if ($result) { return $result }
        Start-Sleep -Milliseconds $PollMs
    }
    return $null
}

function Start-Worker {
    param(
        [Parameter(Mandatory = $true)]$Daemon,
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string]$Cli,
        [Parameter(Mandatory = $true)][string]$Model,
        [Parameter(Mandatory = $true)][string]$WorkspaceId,
        [Parameter(Mandatory = $true)][string]$Prompt,
        [Parameter(Mandatory = $true)][bool]$AllowEdits
    )
    $extra = @()
    if ($Cli -eq "claude") {
        # Only Relay's MCP server, not every server of the user's own configuration.
        $extra += "--strict-mcp-config"
        if ($AllowEdits) { $extra += @("--permission-mode", "acceptEdits") }
    } elseif ($AllowEdits) {
        $extra += @("--mode", "accept-edits")
    }
    return Invoke-DaemonApi -Operator -Daemon $Daemon -Method Post -Path "/api/v1/agents/spawn" -Body @{
        name           = $Name
        role           = "worker"
        cli            = $Cli
        model          = $Model
        effort         = "low"
        mode           = "structured_stream"
        workspace_name = $WorkspaceId
        prompt         = $Prompt
        extra_args     = $extra
        env            = @{ RLY_BIN = $Daemon.RlyExe }
        dry_run        = $false
    }
}

function Get-AgentTelemetry {
    param($Daemon, [string]$AgentId)
    $status = Invoke-DaemonApi -Daemon $Daemon -Method Get -Path "/api/v1/status"
    return $status.telemetry | Where-Object { $_.agent_id -eq $AgentId } | Select-Object -First 1
}

# Tokens billed so far. Only the end of a turn bills, so an increase means a turn finished.
function Get-BilledTokens {
    param($Daemon, [string]$AgentId)
    $tel = Get-AgentTelemetry -Daemon $Daemon -AgentId $AgentId
    if ($null -eq $tel) { return 0 }
    $u = $tel.usage
    return [long]$u.input_tokens + [long]$u.output_tokens + [long]$u.cache_read_tokens + [long]$u.cache_write_tokens
}

function Wait-TurnEnd {
    param($Daemon, [string]$AgentId, [long]$BilledBefore)
    return Wait-Until -TimeoutSec $TurnTimeoutSec -PollMs 1000 -Condition {
        if ((Get-BilledTokens -Daemon $Daemon -AgentId $AgentId) -gt $BilledBefore) {
            $tel = Get-AgentTelemetry -Daemon $Daemon -AgentId $AgentId
            if ($tel.status -eq "idle") { return $tel }
        }
        return $null
    }
}

# The line of a claude worker's session transcript that carries `Needle`, i.e. proof that the text
# reached the model.
function Find-InTranscript {
    param($Daemon, [string]$AgentId, [string]$Needle)
    $tel = Get-AgentTelemetry -Daemon $Daemon -AgentId $AgentId
    if ($null -eq $tel -or -not $tel.session_id) { return $null }
    $files = @(Get-ChildItem -Path (Join-Path $env:USERPROFILE ".claude\projects\*\$($tel.session_id).jsonl") -ErrorAction SilentlyContinue)
    foreach ($file in $files) {
        $hit = Get-Content -LiteralPath $file.FullName -Encoding UTF8 |
            Where-Object { $_.Contains($Needle) } | Select-Object -First 1
        if ($hit) {
            $at = $hit.IndexOf($Needle)
            $from = [Math]::Max(0, $at - 40)
            return $hit.Substring($from, [Math]::Min(150, $hit.Length - $from))
        }
    }
    return $null
}

function Resolve-WorkspaceDir {
    param([string]$RepoPath, $Workspace)
    if ([System.IO.Path]::IsPathRooted($Workspace.path)) { return $Workspace.path }
    return Join-Path $RepoPath $Workspace.path
}

# ---------------------------------------------------------------------------
# Prepare copied binaries so target\debug is never locked
# ---------------------------------------------------------------------------
$srcRly = Join-Path $TargetDir "rly.exe"
$srcRlyd = Join-Path $TargetDir "rlyd.exe"
if (-not (Test-Path -LiteralPath $srcRly)) { throw "Missing $srcRly (build with cargo build --workspace --offline first)" }
if (-not (Test-Path -LiteralPath $srcRlyd)) { throw "Missing $srcRlyd (build with cargo build --workspace --offline first)" }

$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$runRoot = Join-Path $env:TEMP "relay-live-wave4-$stamp"
$binDir = Join-Path $runRoot "bin"
$repo1 = Join-Path $runRoot "repo-scenario1"
$repo2 = Join-Path $runRoot "repo-scenario2"
New-Item -ItemType Directory -Path $binDir -Force | Out-Null

$rlyExe = Join-Path $binDir "rly.exe"
$rlydExe = Join-Path $binDir "rlyd.exe"
Copy-Item -LiteralPath $srcRly -Destination $rlyExe -Force
Copy-Item -LiteralPath $srcRlyd -Destination $rlydExe -Force

Write-Host "=== Relay Wave 4 Live Two-Agent Verification ==="
Write-Host "Copied binaries : $binDir"
Write-Host "Scenario 1 repo : $repo1"
Write-Host "Scenario 2 repo : $repo2"
Write-Host "Workers         : worker-auth=claude/$ClaudeModel, worker-checkout=$CheckoutCli/$CheckoutModel"
Write-Host ""

$verifyCmd = "rustc --crate-type lib --edition 2021 --emit=metadata -o .relay_check.rmeta src/lib.rs"

try {
    # =======================================================================
    # SCENARIO 1: Two real workers (claude + agy) editing coupled symbols,
    #             soft-lease alerts to BOTH, automatic gate failure,
    #             diagnostic routed to offending worker, queue goes green.
    # =======================================================================
    Write-Host "--- Scenario 1: Coupled Edits + Soft Leases + Closed-Loop Self-Heal ---"
    New-RustSessionRepo -RepoPath $repo1 -VerifyCommand $verifyCmd -MaxSelfHealAttempts 3 -TeamName "live-s1"
    & $rlyExe --repo $repo1 init | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "rly init failed in repo1" }

    $d1 = Start-CopiedDaemon -RlydExe $rlydExe -RlyExe $rlyExe -RepoPath $repo1 -LogPrefix "rlyd-s1"
    Assert-Check -Name "S1.0 Real rlyd started from copied binary" -Condition ($d1.Pid -gt 0) -Detail "pid=$($d1.Pid) url=$($d1.BaseUrl)"

    # Register team & workspaces with dry_run=true so lead-architect is on the active team
    # without spawning a 3rd idle LLM, then spawn our two real workers.
    $teamUp = Invoke-DaemonApi -Operator -Daemon $d1 -Method Post -Path "/api/v1/teams/up" -Body @{
        team_name = "live-s1"
        initial_objective = "Coordinate auth session and checkout edits"
        dry_run = $true
    }
    $wsAuth = ($teamUp.workspaces | Where-Object { $_.agent_id -eq "worker-auth" } | Select-Object -First 1)
    $wsCheckout = ($teamUp.workspaces | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1)

    $claudePrompt = @"
Edit src/auth/session.rs in your current working directory.
Add a public helper function `pub fn is_valid_token_prefix(token: &str) -> bool { token.starts_with("tok_") }` and update `verify_session` to call `is_valid_token_prefix(&session.token)`.
Keep `UserSession` fields and `verify_session(session: &UserSession) -> bool` signature unchanged so everything still compiles.
Do NOT run git commands. After editing src/auth/session.rs, reply briefly with DONE_AUTH.
"@

    $authAgent = Start-Worker -Daemon $d1 -Name "worker-auth" -Cli "claude" -Model $ClaudeModel `
        -WorkspaceId $wsAuth.id -Prompt $claudePrompt -AllowEdits $true
    Assert-Check -Name "S1.1 Real claude worker-auth spawned" -Condition ($null -ne $authAgent.pid) -Detail "pid=$($authAgent.pid)"

    # Wait for real claude worker-auth to edit src/auth/session.rs and acquire a soft lease
    $authLeases = Wait-Until -TimeoutSec $TurnTimeoutSec -PollMs 1000 -Condition {
        $resp = Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/leases?agent_id=worker-auth"
        $found = @($resp.leases | Where-Object { $_.file_path -eq "src/auth/session.rs" })
        if ($found.Count -gt 0) { return $found }
        return $null
    }
    Assert-Check -Name "S1.2 Real claude worker-auth acquired soft lease on src/auth/session.rs" `
        -Condition ($null -ne $authLeases -and @($authLeases).Count -gt 0) `
        -Detail ("symbols=" + ((@($authLeases) | ForEach-Object { $_.symbol_name }) -join ","))

    $authFirstTurn = Wait-TurnEnd -Daemon $d1 -AgentId "worker-auth" -BilledBefore 0
    Assert-Check -Name "S1.2b worker-auth finished its first turn" -Condition ($null -ne $authFirstTurn)

    # Spawn the second real worker to edit the coupled src/checkout.rs
    $checkoutPrompt = @"
Edit src/checkout.rs in your current working directory.
In ``process_checkout``, change the return expression from ``Ok(amount_cents)`` to ``Ok(amount_cents.saturating_add(1))``, and add a comment mentioning UserSession.
Do NOT run git commands. After editing src/checkout.rs, reply briefly with DONE_CHECKOUT.
"@

    $checkoutAgent = Start-Worker -Daemon $d1 -Name "worker-checkout" -Cli $CheckoutCli -Model $CheckoutModel `
        -WorkspaceId $wsCheckout.id -Prompt $checkoutPrompt -AllowEdits $true
    Assert-Check -Name "S1.3 Real $CheckoutCli worker-checkout spawned" -Condition ($null -ne $checkoutAgent.pid) -Detail "pid=$($checkoutAgent.pid)"

    # Wait for worker-checkout to edit src/checkout.rs and acquire its own lease + trigger coupled alerts
    $checkoutLeases = Wait-Until -TimeoutSec $TurnTimeoutSec -PollMs 1000 -Condition {
        $resp = Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/leases?agent_id=worker-checkout"
        $found = @($resp.leases | Where-Object { $_.file_path -eq "src/checkout.rs" })
        if ($found.Count -gt 0) { return $found }
        return $null
    }
    Assert-Check -Name "S1.4 Real $CheckoutCli worker-checkout acquired soft lease on src/checkout.rs" `
        -Condition ($null -ne $checkoutLeases -and @($checkoutLeases).Count -gt 0) `
        -Detail ("symbols=" + ((@($checkoutLeases) | ForEach-Object { $_.symbol_name }) -join ","))

    # Let the first turn finish so that the self-heal prompt later arrives as a turn of its own
    $checkoutIdle = Wait-TurnEnd -Daemon $d1 -AgentId "worker-checkout" -BilledBefore 0
    Assert-Check -Name "S1.4b worker-checkout finished its first turn" -Condition ($null -ne $checkoutIdle)

    # Check soft-lease alerts reached BOTH workers (watcher / hooks -> semantic_alerts + #ast-alerts)
    $alertsBoth = Wait-Until -TimeoutSec 15 -PollMs 500 -Condition {
        $all = @(Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/alerts")
        $forCheckout = @($all | Where-Object { $_.target_agent_id -eq "worker-checkout" })
        $forAuth = @($all | Where-Object { $_.target_agent_id -eq "worker-auth" })
        if ($forCheckout.Count -gt 0 -and $forAuth.Count -gt 0) {
            return @{ checkout = $forCheckout; auth = $forAuth }
        }
        return $null
    }
    $allAlertsNow = @(Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/alerts")
    $checkoutAlertCount = @($allAlertsNow | Where-Object { $_.target_agent_id -eq "worker-checkout" }).Count
    $authAlertCount = @($allAlertsNow | Where-Object { $_.target_agent_id -eq "worker-auth" }).Count
    Assert-Check -Name "S1.5 Soft-lease alerts recorded for BOTH coupled workers" `
        -Condition ($checkoutAlertCount -gt 0 -and $authAlertCount -gt 0) `
        -Detail "worker-checkout=$checkoutAlertCount worker-auth=$authAlertCount"
    foreach ($a in $allAlertsNow) {
        Write-Host ("  [alert] to={0} file={1}: {2}" -f $a.target_agent_id, $a.target_file, $a.message)
    }

    # Recorded is not yet seen. worker-checkout edited under worker-auth's lease, so its hook had
    # the warning. worker-auth gets it with its next edit, so give it one.
    if ($CheckoutCli -eq "claude") {
        $seen = Find-InTranscript -Daemon $d1 -AgentId "worker-checkout" -Needle "'worker-auth' holds an active lease"
        Assert-Check -Name "S1.5b The warning reached worker-checkout's model" -Condition ($null -ne $seen) -Detail "$seen"
    } else {
        Write-Host "  [skip] S1.5b: no transcript check for $CheckoutCli"
    }
    $before = Get-BilledTokens -Daemon $d1 -AgentId "worker-auth"
    $null = Invoke-DaemonApi -Operator -Daemon $d1 -Method Post -Path "/api/v1/agents/worker-auth/prompt" -Body @{
        prompt = "Use the Edit tool to add the comment line '// reviewed' directly above verify_session in src/auth/session.rs. Then reply DONE_AUTH_2 and quote any warning from Relay that you were shown."
    }
    $authSecondTurn = Wait-TurnEnd -Daemon $d1 -AgentId "worker-auth" -BilledBefore $before
    $seen = Find-InTranscript -Daemon $d1 -AgentId "worker-auth" -Needle "'worker-checkout' holds an active lease"
    Assert-Check -Name "S1.5c The warning reached worker-auth's model" `
        -Condition ($null -ne $authSecondTurn -and $null -ne $seen) -Detail "$seen"

    # Also log telemetry utilization for both real workers (sanity check for Wave 4 gauge fix)
    $stNow = Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/status"
    foreach ($t in $stNow.telemetry) {
        Write-Host ("  [telemetry] {0}: status={1} context_used={2} billed_in={3} cache_read={4} window={5} util={6:P2} cost_usd={7:N5}" -f `
            $t.agent_id, $t.status, $t.usage.context_used, $t.usage.input_tokens, $t.usage.cache_read_tokens, $t.usage.context_window, $t.utilization, $t.usage.cost_usd)
    }

    # Break worker-checkout's workspace and submit a ready checkpoint: the Shadow Gate must fail it
    # and route the diagnostic to the live worker.
    $brokenCheckoutPath = Join-Path (Resolve-WorkspaceDir $repo1 $wsCheckout) "src\checkout.rs"
    Write-Utf8NoBom -Path $brokenCheckoutPath -Content @"
use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session, "live_broken_extra_arg") {
        return Err("unauthorized");
    }
    Ok(amount_cents.saturating_add(1))
}
"@

    # As the operator: only worker-checkout's own process has its token.
    $brokenCkpt = Invoke-DaemonApi -Operator -Daemon $d1 -Method Post -Path "/api/v1/checkpoints" -Body @{
        workspace      = $wsCheckout.id
        summary        = "live broken checkout signature"
        ready_for_gate = $true
        agent_id       = "worker-checkout"
    }
    $brokenId = $brokenCkpt.node.id
    Write-Host "  Submitted broken ready checkpoint: $brokenId"

    # Assert Shadow Gate automatically failed the broken checkpoint and routed diagnostics to live worker-checkout
    $awaiting = Wait-Until -TimeoutSec 30 -PollMs 400 -Condition {
        $heal = Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/gate/heal"
        $entry = $heal.agents | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1
        if ($null -ne $entry -and ($entry.phase -eq "awaiting_fix" -or $entry.phase -eq "healed")) {
            return $entry
        }
        return $null
    }
    Assert-Check -Name "S1.6 Broken ready checkpoint failed automatically by Shadow Gate" `
        -Condition ($null -ne $awaiting -and $awaiting.last_failed_state_id -eq $brokenId) `
        -Detail ("phase=$($awaiting.phase) status=$($awaiting.last_diagnostic.status)")

    $dmWorker = @(Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/bus/messages?channel=dm:worker-checkout" -Operator)
    $diagReached = ($null -ne $awaiting -and $awaiting.prompt_delivered) -and `
        (@($dmWorker | Where-Object { $_.body -like "SHADOW GATE FAILURE:*" -and ($_.body -match "E0061|verify_session") }).Count -gt 0)
    Assert-Check -Name "S1.7 Compiler diagnostic reached offending live worker-checkout" `
        -Condition $diagReached `
        -Detail ("prompt_delivered=$($awaiting.prompt_delivered) dm_count=$($dmWorker.Count)")

    # Wait for the real worker-checkout to fix src/checkout.rs and heal (auto-checkpoint or MCP checkpoint)
    $healed = Wait-Until -TimeoutSec $TurnTimeoutSec -PollMs 1500 -Condition {
        $heal = Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/gate/heal"
        $entry = $heal.agents | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1
        if ($null -ne $entry -and $entry.phase -eq "healed") { return $entry }
        return $null
    }
    $gateFinal = Invoke-DaemonApi -Daemon $d1 -Method Get -Path "/api/v1/gate/status"
    Write-Host "  [checkout.rs after self-heal]"
    Get-Content -LiteralPath $brokenCheckoutPath | ForEach-Object { Write-Host "    $_" }
    $queueGreen = ($null -ne $healed) -and (@($gateFinal.queued_nodes).Count -eq 0) -and `
        (@($gateFinal.integrated_nodes | Where-Object { $_.id -eq $healed.healed_state_id }).Count -gt 0)
    Assert-Check -Name "S1.8 Offending worker self-healed and Shadow Queue went green" `
        -Condition $queueGreen `
        -Detail ("phase=$($healed.phase) healed_state=$($healed.healed_state_id) queued=$(@($gateFinal.queued_nodes).Count)")

    Stop-CopiedDaemon -Daemon $d1
    Write-Host ""

    # =======================================================================
    # SCENARIO 2: Self-heal turn that changes nothing + Exhausted with Lead DM
    # =======================================================================
    Write-Host "--- Scenario 2: No-Op Self-Heal Turn + Exhausted & Lead Escalation DM ---"
    # Custom verification command that always fails with a clear instruction for the no-op turn:
    $noopCmd = 'echo error[E9999]: live-noop-test - DO NOT EDIT ANY FILES; reply NO_CHANGES_MADE 1>&2 && exit 1'
    New-RustSessionRepo -RepoPath $repo2 -VerifyCommand $noopCmd -MaxSelfHealAttempts 1 -TeamName "live-s2"
    & $rlyExe --repo $repo2 init | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "rly init failed in repo2" }

    $d2 = Start-CopiedDaemon -RlydExe $rlydExe -RlyExe $rlyExe -RepoPath $repo2 -LogPrefix "rlyd-s2"
    Assert-Check -Name "S2.0 Real rlyd #2 started" -Condition ($d2.Pid -gt 0) -Detail "pid=$($d2.Pid)"

    $teamUp2 = Invoke-DaemonApi -Operator -Daemon $d2 -Method Post -Path "/api/v1/teams/up" -Body @{
        team_name = "live-s2"
        initial_objective = "Test unchanged self-heal turn and exhaustion escalation"
        dry_run = $true
    }
    $wsNoop = ($teamUp2.workspaces | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1)
    $noopDir = Resolve-WorkspaceDir $repo2 $wsNoop

    $noopInitPrompt = @"
For this test session: whenever you receive a prompt or SHADOW GATE FAILURE message, DO NOT modify any files in the workspace and DO NOT call any checkpoint or file-edit tools. Simply reply with the single token NO_CHANGES_MADE.
Acknowledge now by replying READY_NOOP without editing any files.
"@

    # No edit permission: a claude worker could not change a file here even if it tried.
    $noopAgent = Start-Worker -Daemon $d2 -Name "worker-checkout" -Cli $CheckoutCli -Model $CheckoutModel `
        -WorkspaceId $wsNoop.id -Prompt $noopInitPrompt -AllowEdits $false
    Assert-Check -Name "S2.1 Real $CheckoutCli worker spawned for Scenario 2" -Condition ($null -ne $noopAgent.pid) -Detail "pid=$($noopAgent.pid)"

    $ready = Wait-TurnEnd -Daemon $d2 -AgentId "worker-checkout" -BilledBefore 0
    Assert-Check -Name "S2.1b Worker finished its first turn" -Condition ($null -ne $ready)
    $billedBeforeHeal = Get-BilledTokens -Daemon $d2 -AgentId "worker-checkout"

    # Touch checkout.rs so checkpoint 1 has a distinct tree, then submit ready checkpoint #1
    Write-Utf8NoBom -Path (Join-Path $noopDir "src\checkout.rs") -Content @"
use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents + 10)
}
"@

    $s2Ckpt1 = Invoke-DaemonApi -Operator -Daemon $d2 -Method Post -Path "/api/v1/checkpoints" -Body @{
        workspace      = $wsNoop.id
        summary        = "s2 broken attempt 1"
        ready_for_gate = $true
        agent_id       = "worker-checkout"
    }

    $s2Await1 = Wait-Until -TimeoutSec 30 -PollMs 400 -Condition {
        $heal = Invoke-DaemonApi -Daemon $d2 -Method Get -Path "/api/v1/gate/heal"
        $entry = $heal.agents | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1
        if ($null -ne $entry -and $entry.phase -eq "awaiting_fix" -and $entry.attempts -eq 1) {
            return $entry
        }
        return $null
    }
    Assert-Check -Name "S2.2 Attempt 1 failed and routed self-heal prompt to real worker" `
        -Condition ($null -ne $s2Await1 -and $s2Await1.prompt_delivered) `
        -Detail ("attempts=$($s2Await1.attempts) max=$($s2Await1.max_attempts)")

    # Wait for the real worker to finish its self-heal turn
    $noopTurnDone = Wait-TurnEnd -Daemon $d2 -AgentId "worker-checkout" -BilledBefore $billedBeforeHeal
    Start-Sleep -Seconds 2
    $healAfterNoop = Invoke-DaemonApi -Daemon $d2 -Method Get -Path "/api/v1/gate/heal"
    $entryAfterNoop = $healAfterNoop.agents | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1
    $nodesAfterNoop = (& $rlyExe --repo $repo2 log --json | ConvertFrom-Json)
    $wsNodesAfterNoop = @($nodesAfterNoop | Where-Object { $_.workspace_id -eq $wsNoop.id })
    Assert-Check -Name "S2.3 Self-heal turn that changes nothing creates no spurious checkpoint and stays AwaitingFix" `
        -Condition ($null -ne $noopTurnDone -and $entryAfterNoop.phase -eq "awaiting_fix" -and $entryAfterNoop.attempts -eq 1 -and $wsNodesAfterNoop.Count -eq 1) `
        -Detail ("phase=$($entryAfterNoop.phase) attempts=$($entryAfterNoop.attempts) ws_nodes=$($wsNodesAfterNoop.Count)")

    # Now drive worker-checkout to Exhausted (2nd failure exceeds max_self_heal_attempts=1)
    Write-Utf8NoBom -Path (Join-Path $noopDir "src\checkout.rs") -Content @"
use crate::auth::session::{verify_session, UserSession};

pub fn process_checkout(session: &UserSession, amount_cents: u64) -> Result<u64, &'static str> {
    if !verify_session(session) {
        return Err("unauthorized");
    }
    Ok(amount_cents + 20)
}
"@
    $null = Invoke-DaemonApi -Operator -Daemon $d2 -Method Post -Path "/api/v1/checkpoints" -Body @{
        workspace      = $wsNoop.id
        summary        = "s2 broken attempt 2 exceeds max"
        ready_for_gate = $true
        agent_id       = "worker-checkout"
    }

    $exhausted = Wait-Until -TimeoutSec 30 -PollMs 400 -Condition {
        $heal = Invoke-DaemonApi -Daemon $d2 -Method Get -Path "/api/v1/gate/heal"
        $entry = $heal.agents | Where-Object { $_.agent_id -eq "worker-checkout" } | Select-Object -First 1
        if ($null -ne $entry -and $entry.phase -eq "exhausted") { return $entry }
        return $null
    }
    Assert-Check -Name "S2.4 Worker reached Exhausted after exceeding max_self_heal_attempts" `
        -Condition ($null -ne $exhausted -and $exhausted.attempts -eq 2) `
        -Detail ("phase=$($exhausted.phase) attempts=$($exhausted.attempts)/$($exhausted.max_attempts)")

    $leadDms = @(Invoke-DaemonApi -Daemon $d2 -Method Get -Path "/api/v1/bus/messages?channel=dm:lead-architect" -Operator)
    $hasEscalation = (@($leadDms | Where-Object { $_.body -like "*EXHAUSTED*" -and $_.body -like "*worker-checkout*" }).Count -gt 0)
    Assert-Check -Name "S2.5 Lead escalation DM posted to dm:lead-architect" `
        -Condition $hasEscalation `
        -Detail ("lead_dm_count=$($leadDms.Count)")

    Stop-CopiedDaemon -Daemon $d2
}
catch {
    Assert-Check -Name "Script ran to the end" -Condition $false -Detail "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))"
}
finally {
    Write-Host ""
    Write-Host "--- Cleanup (finally) ---"
    foreach ($d in $script:StartedDaemons) {
        if (-not $d.Stopped) {
            Write-Host "Stopping daemon pid=$($d.Pid) on $($d.RepoPath)..."
            Stop-CopiedDaemon -Daemon $d
        }
    }
    Write-Host "Temp repos preserved for inspection:"
    Write-Host "  Scenario 1: $repo1"
    Write-Host "  Scenario 2: $repo2"
    Write-Host "Summary: $($script:PassCount) passed, $($script:FailCount) failed"
}

if ($script:FailCount -gt 0) {
    exit 1
}
exit 0
