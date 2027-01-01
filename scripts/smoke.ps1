<#
.SYNOPSIS
    Live Windows smoke test for Relay. No model tokens are spent: the script plays both workers.

.DESCRIPTION
    Copies rly.exe and rlyd.exe out of target\debug (build first with `cargo build --workspace`),
    creates a temporary Git repo, starts a real rlyd and checks: watcher soft leases, pre-edit
    hook warnings (coupled editor, lease holder, unrelated file, no permission granted), the
    automatic Shadow Gate failure, self-heal state surviving a daemon restart, healing, and
    promote through the daemon to a branch that is not checked out. Also checks that the agent
    token (.relay\daemon.json) is refused on promote and the operator token is accepted.
    Then a verification command that leaves a child process behind: the child is gone when the
    run ends, and `rly daemon stop` during such a run ends the daemon and the child.
    Prints one CHECK line per assertion and a summary; exit code 1 if any check is False.
    Stops every daemon it starts. The temp folder path is printed and left in place.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\smoke.ps1
#>
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$S = Join-Path $env:TEMP ("relay-smoke-" + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Force "$S\bin" | Out-Null
Copy-Item "$root\target\debug\rly.exe", "$root\target\debug\rlyd.exe" "$S\bin\" -ErrorAction Stop
"Smoke folder: $S"
$rly = Join-Path $S 'bin\rly.exe'
$repo = Join-Path $S 'repo'
New-Item -ItemType Directory -Force "$repo\src\auth" | Out-Null
Set-Location $repo
function Step($t) { "`n===== $t =====" }
function W($path, $text) { [IO.File]::WriteAllText($path, $text.Replace("`r`n", "`n")) }

W "$repo\src\auth\session.ts" "export interface UserSession { id: string }`nexport function verifySession(s: UserSession): boolean { return s.id.length > 0 }`n"
W "$repo\src\checkout.ts" "import { UserSession, verifySession } from './auth/session'`nexport function checkout(s: UserSession): number { return verifySession(s) ? 1 : 0 }`n"
W "$repo\src\util.ts" "export function add(a: number, b: number): number { return a + b }`n"
# The children that the verification command leaves behind are pings with a `-w` value of this
# run, by which the script finds them (and never another ping).
$leftoverMark = 3000 + ($PID % 1000)
$hangMark = 4000 + ($PID % 1000)
# check.cmd fails on BROKEN. With src\leftover.flag or src\hang.flag in the tree it starts such a
# child and stays until the script has seen it and writes the go file (60 s at most).
$check = @"
@echo off
if exist src\hang.flag goto hang
if exist src\leftover.flag goto leftover
findstr /C:"BROKEN" src\checkout.ts >nul 2>nul
if %errorlevel%==0 (
  echo src/checkout.ts:2:1 error TS2554: BROKEN call to verifySession 1>&2
  exit /b 1
)
exit /b 0
:leftover
start "" /b ping -n 600 -w $leftoverMark 127.0.0.1
set "go=$S\go-leftover"
goto wait
:hang
start "" /b ping -n 600 -w $hangMark 127.0.0.1
set "go=$S\go-hang"
:wait
set n=0
:again
if exist "%go%" exit /b 0
set /a n+=1
if %n% geq 60 exit /b 0
ping -n 2 127.0.0.1 >nul
goto again

"@
[IO.File]::WriteAllText("$repo\check.cmd", ($check -replace "`r?`n", "`r`n"))
git init -q . ; git config user.email smoke@example.com ; git config user.name smoke ; git config core.autocrlf false
git add -A ; git commit -q -m init
$base = (git rev-parse --abbrev-ref HEAD | Out-String).Trim()

Step 'rly init'
& $rly init
$toml = Get-Content relay.toml -Raw
$toml = $toml -replace '(?m)^command = ".*"$', 'command = ".\\check.cmd"'
W "$repo\relay.toml" $toml
Get-Content relay.toml
git add -A ; git commit -q -m relay

Step 'workspaces'
& $rly ws create ws-auth --agent worker-auth --role worker
& $rly ws create ws-checkout --agent worker-checkout --role worker


# The daemon's operator token file goes here, not into the user's own folder.
$oldOperatorDir = $env:RLY_OPERATOR_DIR
$env:RLY_OPERATOR_DIR = Join-Path $S 'operator'

function Read-AgentLock { Get-Content "$repo\.relay\daemon.json" -Raw | ConvertFrom-Json }
function Invoke-Promote($token, $body) {
    $lock = Read-AgentLock
    try {
        $r = Invoke-WebRequest -UseBasicParsing -Method Post -Uri "http://$($lock.host):$($lock.port)/api/v1/promote" -Headers @{ Authorization = "Bearer $token" } -ContentType 'application/json' -Body $body -TimeoutSec 60
        return @{ Status = [int]$r.StatusCode; Body = "$($r.Content)" }
    } catch {
        return @{ Status = [int]$_.Exception.Response.StatusCode; Body = "$($_.ErrorDetails.Message)" }
    }
}
function Start-Daemon { Start-Process -FilePath $rly -ArgumentList 'daemon', 'serve', '--port', '0', '--repo', $repo -PassThru -WindowStyle Hidden -RedirectStandardOutput "$S\rlyd.out" -RedirectStandardError "$S\rlyd.err" }
function Wait-Daemon { for ($i = 0; $i -lt 75 -and -not (Test-Path "$repo\.relay\daemon.json"); $i++) { Start-Sleep -Milliseconds 200 } }
function Wait-Heal($phase) { for ($i = 0; $i -lt 80; $i++) { $h = & $rly gate heal --json | Out-String; if ($h -match ('"phase":\s*"' + $phase + '"')) { return $true }; Start-Sleep -Milliseconds 250 }; return $false }
# The process ids of the children with this `-w` value.
function Get-Child($mark) { @(Get-CimInstance Win32_Process -Filter "Name='PING.EXE'" | Where-Object { $_.CommandLine -match " -w $mark " } | ForEach-Object { $_.ProcessId }) }
function Wait-Child($mark) { for ($i = 0; $i -lt 120; $i++) { if ((Get-Child $mark).Count -gt 0) { return $true }; Start-Sleep -Milliseconds 250 }; return $false }
function Wait-NoChild($mark) { for ($i = 0; $i -lt 40; $i++) { if ((Get-Child $mark).Count -eq 0) { return $true }; Start-Sleep -Milliseconds 250 }; return $false }
$daemon = Start-Daemon
$log = New-Object System.Collections.ArrayList
& {
try {
    Wait-Daemon
    Step 'worker-auth edits UserSession (watcher only)'
    W "$repo\.relay\workspaces\ws-auth\src\auth\session.ts" "export interface UserSession { id: string; tenant: string }`nexport function verifySession(s: UserSession): boolean { return s.id.length > 0 }`n"
    $found = $false
    for ($i = 0; $i -lt 40; $i++) { $l = & $rly leases --json | Out-String; if ($l -match 'UserSession') { $found = $true; break }; Start-Sleep -Milliseconds 250 }
    "CHECK lease via watcher: $found"

    Step 'worker-checkout breaks build -> automatic gate'
    $o = & $rly hook pre-edit --agent worker-checkout --workspace ws-checkout --file src/checkout.ts | Out-String
    "CHECK coupled editor warned: $($o -match 'SEMANTIC ALERT')"
    $json = '{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{"file_path":"' + ("$repo\.relay\workspaces\ws-checkout\src\checkout.ts").Replace('\', '\\') + '"}}'
    $o = $json | & $rly hook pre-edit --agent worker-checkout --workspace ws-checkout --format claude | Out-String
    $o
    "CHECK claude warn output grants no permission: $(-not ($o -match 'permissionDecision'))"
    W "$repo\.relay\workspaces\ws-checkout\src\checkout.ts" "import { UserSession, verifySession } from './auth/session'`nexport function checkout(s: UserSession): number { return verifySession(s, BROKEN) ? 1 : 0 }`n"
    # No agent runs in this script, so there is no own token and rlyd takes no lease from this
    # hook: it has to stay quiet. The script records the edit as the operator instead, so that the
    # lease holder's warning below does not race the watcher.
    & $rly hook post-edit --agent worker-checkout --workspace ws-checkout --file src/checkout.ts | Out-Null
    & $rly leases touch ws-checkout src/checkout.ts | Out-Null
    $o = & $rly hook pre-edit --agent worker-checkout --workspace ws-checkout --file src/util.ts | Out-String
    "CHECK unrelated file gets no alert: $(-not ($o -match 'SEMANTIC ALERT'))"
    $o = & $rly hook pre-edit --agent worker-auth --workspace ws-auth --file src/auth/session.ts | Out-String
    $o
    "CHECK lease holder warned on its leased file: $($o -match 'SEMANTIC ALERT')"
    & $rly checkpoint ws-checkout -m 'break checkout' --ready
    "CHECK awaiting_fix before restart: $(Wait-Heal 'awaiting_fix')"
    & $rly gate heal

    Step 'RESTART daemon mid-self-heal'
    $sw = [Diagnostics.Stopwatch]::StartNew(); & $rly daemon stop; $daemon.WaitForExit(15000) | Out-Null
    "CHECK daemon stopped and daemon.json removed: $($daemon.HasExited -and -not (Test-Path "$repo\.relay\daemon.json")) ($($sw.ElapsedMilliseconds) ms)"
    $daemon = Start-Daemon; Wait-Daemon
    $h = & $rly gate heal --json | Out-String
    $h
    "CHECK state restored awaiting_fix attempt 1: $(($h -match '"phase":\s*"awaiting_fix"') -and ($h -match '"attempts":\s*1'))"

    Step 'fix + ready checkpoint -> green'
    W "$repo\.relay\workspaces\ws-checkout\src\checkout.ts" "import { UserSession, verifySession } from './auth/session'`nexport function checkout(s: UserSession): number { return verifySession(s) ? 2 : 0 }`n"
    & $rly checkpoint ws-checkout -m 'fix checkout' --ready
    "CHECK healed after restart: $(Wait-Heal 'healed')"
    & $rly gate status

    Step 'promote with the agent token'
    $r = Invoke-Promote (Read-AgentLock).token '{"target_branch":"release","commit_message":"by an agent"}'
    "$($r.Status) $($r.Body)"
    "CHECK agent token refused on promote: $(($r.Status -eq 403) -and ($r.Body -match 'operator_token_required') -and -not (git branch --list release))"

    Step 'promote through the daemon to branch release (default branch checked out)'
    & $rly promote --branch release -m 'release: checkout fix'
    "promote exit: $LASTEXITCODE"
    git log --oneline -1 release
    "CHECK release has fix: $((git show release:src/checkout.ts | Out-String) -match '\? 2 : 0')"
    "CHECK default branch untouched: $(-not ((git show "${base}:src/checkout.ts" | Out-String) -match '\? 2 : 0'))"
    Step 'same line again after promote -> must integrate, not CONFLICT'
    W "$repo\.relay\workspaces\ws-checkout\src\checkout.ts" "import { UserSession, verifySession } from './auth/session'`nexport function checkout(s: UserSession): number { return verifySession(s) ? 3 : 0 }`n"
    & $rly checkpoint ws-checkout -m 'checkout again' --ready
    $integrated = $false
    for ($i = 0; $i -lt 40; $i++) {
        $g = & $rly gate status | Out-String
        if (($g -match 'Conflict \(0\)') -and ($g -match 'checkout again') -and ($g -match 'Queued \(0\)')) { $integrated = $true; break }
        Start-Sleep -Milliseconds 500
    }
    $g
    "CHECK follow-up integrated without conflict: $integrated"
    Step 'promote with the operator token'
    $operator = Get-Content (Read-AgentLock).operator_lock -Raw | ConvertFrom-Json
    $r = Invoke-Promote $operator.token '{"target_branch":"release","commit_message":"release: checkout again"}'
    "$($r.Status) $($r.Body)"
    "CHECK operator token accepted on promote: $(($r.Status -eq 200) -and ((git show release:src/checkout.ts | Out-String) -match '\? 3 : 0'))"
    Step 'canonical repo purity'
    git status --short
    git branch --list

    Step 'verification command leaves a child behind'
    W "$repo\.relay\workspaces\ws-checkout\src\leftover.flag" "x`n"
    & $rly checkpoint ws-checkout -m 'leftover child' --ready
    $seen = Wait-Child $leftoverMark
    "CHECK verification child seen running: $seen"
    W "$S\go-leftover" "go`n"
    "CHECK child of a finished verification run is gone: $($seen -and (Wait-NoChild $leftoverMark))"
    for ($i = 0; $i -lt 40; $i++) { $g = & $rly gate status | Out-String; if (($g -match 'leftover child') -and ($g -match 'Queued \(0\)')) { break }; Start-Sleep -Milliseconds 500 }
    $g

    Step 'daemon stop while such a verification run is in flight'
    W "$repo\.relay\workspaces\ws-checkout\src\hang.flag" "x`n"
    & $rly checkpoint ws-checkout -m 'hanging run' --ready
    $seen = Wait-Child $hangMark
    "CHECK child of the in-flight run seen running: $seen"
    $sw = [Diagnostics.Stopwatch]::StartNew(); & $rly daemon stop; $daemon.WaitForExit(15000) | Out-Null
    $ms = $sw.ElapsedMilliseconds
    "CHECK daemon stop during a verification run ends the daemon: $($seen -and $daemon.HasExited -and ($ms -lt 15000) -and -not (Test-Path "$repo\.relay\daemon.json")) ($ms ms)"
    "CHECK child of the stopped run is gone: $($seen -and (Wait-NoChild $hangMark))"
    # For the shutdown below; the interrupted run, if it starts again, may now finish.
    W "$S\go-hang" "go`n"
    $daemon = Start-Daemon; Wait-Daemon
}
finally {
    Step 'shutdown'
    & $rly daemon stop
    Start-Sleep -Seconds 2
    # Only after a failed check: the children of this run that are still there.
    foreach ($id in @(Get-Child $leftoverMark) + @(Get-Child $hangMark)) { "killing leftover child pid $id"; Stop-Process -Id $id -Force -ErrorAction SilentlyContinue }
    if (-not $daemon.HasExited) { "daemon still alive, killing pid $($daemon.Id)"; Stop-Process -Id $daemon.Id -Force } else { "daemon exited with code $($daemon.ExitCode)" }
    "CHECK daemon.json removed: $(-not (Test-Path "$repo\.relay\daemon.json"))"
    "CHECK no leftover processes: $(0 -eq @(Get-Process rly, rlyd -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$S*" }).Count)"
    '--- rlyd stderr tail'; Get-Content "$S\rlyd.err" -Tail 6 -ErrorAction SilentlyContinue
}
} 2>&1 | ForEach-Object { [void]$log.Add("$_"); $_ }
$env:RLY_OPERATOR_DIR = $oldOperatorDir
$checks = @($log | Where-Object { $_ -match '^CHECK ' })
$bad = @($checks | Where-Object { $_ -match ': False' })
"`nSummary: $($checks.Count - $bad.Count) of $($checks.Count) checks passed"
if ($bad.Count -gt 0) { $bad; exit 1 }
