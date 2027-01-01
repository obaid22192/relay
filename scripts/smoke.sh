#!/bin/sh
# Live smoke test for Relay on Linux and macOS (POSIX port of smoke.ps1). No model tokens are
# spent: the script plays both workers.
#
# Usage: sh scripts/smoke.sh [BIN_DIR]
#   BIN_DIR  folder holding `rly` and `rlyd`. Without it the script runs `cargo build --workspace`
#            and takes them from target/debug (or $CARGO_TARGET_DIR/debug).
#
# Copies the binaries into a temp folder, creates a temporary Git repo there, starts a real daemon
# and checks: watcher soft leases, pre-edit hook warnings (coupled editor, lease holder, unrelated
# file, no permission granted), the automatic Shadow Gate failure, self-heal state surviving a
# daemon restart, healing, and promote through the daemon to a branch that is not checked out.
# Also checks that the agent token (.relay/daemon.json) is refused on promote and the operator
# token is accepted. Then a verification command that leaves a child process behind: the child is
# gone when the run ends, and `rly daemon stop` during such a run ends the daemon and the child.
# Needs curl.
# Prints one CHECK line per assertion and a summary. Exits 1 if any check is False or did not run,
# 2 if the test could not be set up. Stops every daemon it starts, also when interrupted. The temp
# folder path is printed and left in place.

set -u

EXPECTED_CHECKS=21
RUN_CHECKS=0
PASSED_CHECKS=0
BAD_CHECKS=""
DAEMON_PIDS=""
DAEMON_PID=""
S=""
REPO=""
RLY=""
# The children that the verification command leaves behind are `sleep`s of a length of this run,
# by which the script finds them (and never another sleep). The two ranges do not overlap.
LEFTOVER_SECS=$((600 + $$ % 1000))
HANG_SECS=$((1700 + $$ % 1000))

die() {
    echo "smoke: $*" >&2
    exit 2
}

# check NAME STATUS [DETAIL] -- STATUS 0 is a pass, like a command's exit status.
check() {
    RUN_CHECKS=$((RUN_CHECKS + 1))
    if [ "$2" -eq 0 ]; then
        PASSED_CHECKS=$((PASSED_CHECKS + 1))
        verdict=True
    else
        verdict=False
    fi
    line="CHECK $1: $verdict"
    [ $# -ge 3 ] && line="$line $3"
    echo "$line"
    if [ "$verdict" = False ]; then
        BAD_CHECKS="$BAD_CHECKS$line
"
    fi
}

step() {
    printf '\n===== %s =====\n' "$1"
}

# True while the process runs. An exited child that was not waited for yet (state Z) is not.
running() {
    state=$(ps -o stat= -p "$1" 2>/dev/null | tr -d ' ')
    case "$state" in
        '' | Z*) return 1 ;;
        *) return 0 ;;
    esac
}

wait_exit() { # PID SECONDS
    i=0
    while running "$1"; do
        i=$((i + 1))
        [ "$i" -gt $(($2 * 10)) ] && return 1
        sleep 0.1
    done
    return 0
}

# The process ids of the children that sleep this long. Fails if `ps` does.
children() { # SECONDS
    listing=$(ps -A -o pid=,args= 2>/dev/null) || return 1
    printf '%s\n' "$listing" |
        awk -v secs="$1" '($2 == "sleep" || $2 ~ /\/sleep$/) && $3 == secs { print $1 }'
}

wait_child() { # SECONDS_OF_THE_CHILD
    i=0
    while [ "$i" -lt 150 ]; do
        [ -n "$(children "$1")" ] && return 0
        sleep 0.2
        i=$((i + 1))
    done
    return 1
}

wait_no_child() { # SECONDS_OF_THE_CHILD
    i=0
    while [ "$i" -lt 50 ]; do
        found=$(children "$1") && [ -z "$found" ] && return 0
        sleep 0.2
        i=$((i + 1))
    done
    return 1
}

cleanup() {
    status=$?
    trap - EXIT INT TERM HUP
    # Only after a failed check or an interrupt: the children of this run that are still there.
    for pid in $(children "$LEFTOVER_SECS") $(children "$HANG_SECS"); do
        echo "smoke: killing leftover child pid $pid"
        kill -KILL "$pid" 2>/dev/null
    done
    for pid in $DAEMON_PIDS; do
        running "$pid" || continue
        echo "smoke: stopping daemon pid $pid"
        kill -TERM "$pid" 2>/dev/null
        if ! wait_exit "$pid" 10; then
            echo "smoke: daemon pid $pid ignored SIGTERM, killing it"
            kill -KILL "$pid" 2>/dev/null
        fi
    done
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

start_daemon() {
    "$RLY" daemon serve --port 0 --repo "$REPO" >"$S/rlyd.out" 2>>"$S/rlyd.err" &
    DAEMON_PID=$!
    DAEMON_PIDS="$DAEMON_PIDS $DAEMON_PID"
}

wait_daemon() {
    i=0
    while [ ! -f "$REPO/.relay/daemon.json" ] && [ "$i" -lt 150 ]; do
        running "$DAEMON_PID" || break
        sleep 0.1
        i=$((i + 1))
    done
}

wait_heal() { # PHASE
    i=0
    while [ "$i" -lt 80 ]; do
        if "$RLY" gate heal --json 2>/dev/null |
            grep -Eq "\"phase\":[[:space:]]*\"$1\""; then
            return 0
        fi
        sleep 0.25
        i=$((i + 1))
    done
    return 1
}

warned() { # TEXT
    printf '%s\n' "$1" | grep -q 'SEMANTIC ALERT'
}

lock_string() { # FIELD FILE
    sed -n "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$2"
}

# Prints the HTTP status; the body goes to $S/promote.json.
api_promote() { # TOKEN JSON
    port=$(sed -n 's/.*"port"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' \
        "$REPO/.relay/daemon.json")
    rm -f "$S/promote.json"
    curl -sS --max-time 60 -o "$S/promote.json" -w '%{http_code}' -X POST \
        -H "Authorization: Bearer $1" -H 'Content-Type: application/json' \
        --data "$2" "http://127.0.0.1:$port/api/v1/promote"
}

# ---------------------------------------------------------------------------------------------

command -v curl >/dev/null || die "curl is needed"
root=$(cd "$(dirname "$0")/.." && pwd -P) || die "cannot find the repository root"

if [ $# -ge 1 ]; then
    bin_dir=$1
else
    (cd "$root" && cargo build --workspace) || die "cargo build failed"
    bin_dir=${CARGO_TARGET_DIR:-$root/target}/debug
fi
[ -x "$bin_dir/rly" ] && [ -x "$bin_dir/rlyd" ] || die "no rly and rlyd in $bin_dir"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/relay-smoke-XXXXXX") || die "mktemp failed"
# Resolve symlinks (macOS /tmp), so paths match the ones the daemon sees.
S=$(cd "$tmp" && pwd -P) || die "cannot enter $tmp"
mkdir -p "$S/bin" "$S/repo/src/auth" || die "cannot create folders in $S"
cp "$bin_dir/rly" "$bin_dir/rlyd" "$S/bin/" || die "cannot copy the binaries"
echo "Smoke folder: $S"
RLY="$S/bin/rly"
REPO="$S/repo"
# The daemon's operator token file goes here, not into the user's own folder.
export RLY_OPERATOR_DIR="$S/operator"
cd "$REPO" || die "cannot enter $REPO"

cat >src/auth/session.ts <<'EOF'
export interface UserSession { id: string }
export function verifySession(s: UserSession): boolean { return s.id.length > 0 }
EOF
cat >src/checkout.ts <<'EOF'
import { UserSession, verifySession } from './auth/session'
export function checkout(s: UserSession): number { return verifySession(s) ? 1 : 0 }
EOF
cat >src/util.ts <<'EOF'
export function add(a: number, b: number): number { return a + b }
EOF
# check.sh fails on BROKEN. With src/leftover.flag or src/hang.flag in the tree it leaves a child
# behind and stays until the script has seen it and writes the go file (60 s at most).
cat >check.sh <<EOF
child=
if [ -f src/hang.flag ]; then
    child=$HANG_SECS go='$S/go-hang'
elif [ -f src/leftover.flag ]; then
    child=$LEFTOVER_SECS go='$S/go-leftover'
fi
EOF
cat >>check.sh <<'EOF'
if [ -n "$child" ]; then
    sleep "$child" &
    n=0
    while [ ! -e "$go" ] && [ "$n" -lt 300 ]; do
        sleep 0.2
        n=$((n + 1))
    done
    exit 0
fi
if grep -q BROKEN src/checkout.ts 2>/dev/null; then
    echo "src/checkout.ts:2:1 error TS2554: BROKEN call to verifySession" >&2
    exit 1
fi
exit 0
EOF

git init -q . || die "git init failed"
git config user.email smoke@example.com
git config user.name smoke
git config core.autocrlf false
git config commit.gpgsign false
git add -A && git commit -q -m init || die "initial commit failed"
base=$(git rev-parse --abbrev-ref HEAD)

step 'rly init'
"$RLY" init --verify-cmd 'sh ./check.sh' || die "rly init failed"
cat relay.toml
git add -A && git commit -q -m relay || die "commit after rly init failed"

step 'workspaces'
"$RLY" ws create ws-auth --agent worker-auth --role worker || die "ws create ws-auth failed"
"$RLY" ws create ws-checkout --agent worker-checkout --role worker ||
    die "ws create ws-checkout failed"
ws_auth="$REPO/.relay/workspaces/ws-auth"
ws_checkout="$REPO/.relay/workspaces/ws-checkout"

start_daemon
wait_daemon

step 'worker-auth edits UserSession (watcher only)'
cat >"$ws_auth/src/auth/session.ts" <<'EOF'
export interface UserSession { id: string; tenant: string }
export function verifySession(s: UserSession): boolean { return s.id.length > 0 }
EOF
found=1
i=0
while [ "$i" -lt 40 ]; do
    if "$RLY" leases --json 2>/dev/null | grep -q UserSession; then
        found=0
        break
    fi
    sleep 0.25
    i=$((i + 1))
done
check 'lease via watcher' "$found"

step 'worker-checkout breaks build -> automatic gate'
o=$("$RLY" hook pre-edit --agent worker-checkout --workspace ws-checkout \
    --file src/checkout.ts 2>&1)
warned "$o"
check 'coupled editor warned' $?
o=$(printf '{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{"file_path":"%s"}}' \
    "$ws_checkout/src/checkout.ts" |
    "$RLY" hook pre-edit --agent worker-checkout --workspace ws-checkout --format claude 2>&1)
hook_status=$?
printf '%s\n' "$o"
# A hook that failed or printed nothing grants no permission either, but proves nothing.
[ "$hook_status" -eq 0 ] && warned "$o" && ! printf '%s\n' "$o" | grep -q permissionDecision
check 'claude warn output grants no permission' $?
cat >"$ws_checkout/src/checkout.ts" <<'EOF'
import { UserSession, verifySession } from './auth/session'
export function checkout(s: UserSession): number { return verifySession(s, BROKEN) ? 1 : 0 }
EOF
# No agent runs in this script, so there is no own token and rlyd takes no lease from this hook:
# it has to stay quiet. The script records the edit as the operator instead, so that the lease
# holder's warning below does not race the watcher.
"$RLY" hook post-edit --agent worker-checkout --workspace ws-checkout \
    --file src/checkout.ts >/dev/null
"$RLY" leases touch ws-checkout src/checkout.ts >/dev/null
o=$("$RLY" hook pre-edit --agent worker-checkout --workspace ws-checkout --file src/util.ts 2>&1)
hook_status=$?
[ "$hook_status" -eq 0 ] && ! warned "$o"
check 'unrelated file gets no alert' $?
o=$("$RLY" hook pre-edit --agent worker-auth --workspace ws-auth \
    --file src/auth/session.ts 2>&1)
printf '%s\n' "$o"
warned "$o"
check 'lease holder warned on its leased file' $?
"$RLY" checkpoint ws-checkout -m 'break checkout' --ready
wait_heal awaiting_fix
check 'awaiting_fix before restart' $?
"$RLY" gate heal

step 'RESTART daemon mid-self-heal'
stop_started=$(date +%s)
"$RLY" daemon stop
wait_exit "$DAEMON_PID" 15 && [ ! -e "$REPO/.relay/daemon.json" ]
check 'daemon stopped and daemon.json removed' $? "($(($(date +%s) - stop_started)) s)"
start_daemon
wait_daemon
h=$("$RLY" gate heal --json 2>&1)
printf '%s\n' "$h"
printf '%s\n' "$h" | grep -Eq '"phase":[[:space:]]*"awaiting_fix"' &&
    printf '%s\n' "$h" | grep -Eq '"attempts":[[:space:]]*1([^0-9]|$)'
check 'state restored awaiting_fix attempt 1' $?

step 'fix + ready checkpoint -> green'
cat >"$ws_checkout/src/checkout.ts" <<'EOF'
import { UserSession, verifySession } from './auth/session'
export function checkout(s: UserSession): number { return verifySession(s) ? 2 : 0 }
EOF
"$RLY" checkpoint ws-checkout -m 'fix checkout' --ready
wait_heal healed
check 'healed after restart' $?
"$RLY" gate status

step 'promote with the agent token'
agent_token=$(lock_string token "$REPO/.relay/daemon.json")
status=$(api_promote "$agent_token" '{"target_branch":"release","commit_message":"by an agent"}')
printf '%s %s\n' "$status" "$(cat "$S/promote.json" 2>/dev/null)"
[ "$status" = 403 ] && grep -q operator_token_required "$S/promote.json" &&
    ! git rev-parse -q --verify refs/heads/release >/dev/null
check 'agent token refused on promote' $?

step 'promote through the daemon to branch release (default branch checked out)'
"$RLY" promote --branch release -m 'release: checkout fix'
echo "promote exit: $?"
git log --oneline -1 release
git show release:src/checkout.ts 2>/dev/null | grep -qF '? 2 : 0'
check 'release has fix' $?
base_checkout=$(git show "$base:src/checkout.ts") &&
    ! printf '%s\n' "$base_checkout" | grep -qF '? 2 : 0'
check 'default branch untouched' $?

step 'same line again after promote -> must integrate, not CONFLICT'
cat >"$ws_checkout/src/checkout.ts" <<'EOF'
import { UserSession, verifySession } from './auth/session'
export function checkout(s: UserSession): number { return verifySession(s) ? 3 : 0 }
EOF
"$RLY" checkpoint ws-checkout -m 'checkout again' --ready
integrated=1
i=0
while [ "$i" -lt 40 ]; do
    g=$("$RLY" gate status 2>&1)
    if printf '%s\n' "$g" | grep -qF 'Conflict (0)' &&
        printf '%s\n' "$g" | grep -qF 'checkout again' &&
        printf '%s\n' "$g" | grep -qF 'Queued (0)'; then
        integrated=0
        break
    fi
    sleep 0.5
    i=$((i + 1))
done
printf '%s\n' "$g"
check 'follow-up integrated without conflict' "$integrated"

step 'promote with the operator token'
operator_file=$(lock_string operator_lock "$REPO/.relay/daemon.json")
operator_token=$(lock_string token "$operator_file")
status=$(api_promote "$operator_token" \
    '{"target_branch":"release","commit_message":"release: checkout again"}')
printf '%s %s\n' "$status" "$(cat "$S/promote.json" 2>/dev/null)"
[ "$status" = 200 ] && git show release:src/checkout.ts 2>/dev/null | grep -qF '? 3 : 0'
check 'operator token accepted on promote' $?

step 'canonical repo purity'
git status --short
git branch --list

step 'verification command leaves a child behind'
echo x >"$ws_checkout/src/leftover.flag"
"$RLY" checkpoint ws-checkout -m 'leftover child' --ready
wait_child "$LEFTOVER_SECS"
seen=$?
check 'verification child seen running' "$seen"
echo go >"$S/go-leftover"
[ "$seen" -eq 0 ] && wait_no_child "$LEFTOVER_SECS"
check 'child of a finished verification run is gone' $?
i=0
while [ "$i" -lt 40 ]; do
    g=$("$RLY" gate status 2>&1)
    printf '%s\n' "$g" | grep -qF 'leftover child' &&
        printf '%s\n' "$g" | grep -qF 'Queued (0)' && break
    sleep 0.5
    i=$((i + 1))
done
printf '%s\n' "$g"

step 'daemon stop while such a verification run is in flight'
echo x >"$ws_checkout/src/hang.flag"
"$RLY" checkpoint ws-checkout -m 'hanging run' --ready
wait_child "$HANG_SECS"
seen=$?
check 'child of the in-flight run seen running' "$seen"
stop_started=$(date +%s)
"$RLY" daemon stop
wait_exit "$DAEMON_PID" 15
exited=$?
stop_seconds=$(($(date +%s) - stop_started))
[ "$seen" -eq 0 ] && [ "$exited" -eq 0 ] && [ "$stop_seconds" -le 15 ] &&
    [ ! -e "$REPO/.relay/daemon.json" ]
check 'daemon stop during a verification run ends the daemon' $? "($stop_seconds s)"
[ "$seen" -eq 0 ] && wait_no_child "$HANG_SECS"
check 'child of the stopped run is gone' $?
# For the shutdown below; the interrupted run, if it starts again, may now finish.
echo go >"$S/go-hang"
start_daemon
wait_daemon

step 'shutdown'
"$RLY" daemon stop
if wait_exit "$DAEMON_PID" 15; then
    wait "$DAEMON_PID"
    echo "daemon exited with code $?"
else
    echo "daemon still alive, killing pid $DAEMON_PID"
    kill -KILL "$DAEMON_PID" 2>/dev/null
fi
[ ! -e "$REPO/.relay/daemon.json" ]
check 'daemon.json removed' $?
# Processes started from this run's copy of the binaries. The path goes through the environment so
# that awk does not match its own command line.
listing=$(ps -A -o pid=,args= 2>/dev/null) # a failing ps must not look like an empty list
ps_status=$?
leftover=$(printf '%s\n' "$listing" | SMOKE_BIN="$S/bin/" awk 'index($0, ENVIRON["SMOKE_BIN"])')
[ "$ps_status" -eq 0 ] && [ -z "$leftover" ]
check 'no leftover processes' $?
[ -n "$leftover" ] && printf '%s\n' "$leftover"
echo '--- rlyd stderr tail'
tail -n 6 "$S/rlyd.err" 2>/dev/null

printf '\nSummary: %s of %s checks passed\n' "$PASSED_CHECKS" "$RUN_CHECKS"
if [ "$RUN_CHECKS" -ne "$EXPECTED_CHECKS" ]; then
    echo "expected $EXPECTED_CHECKS checks, ran $RUN_CHECKS"
    exit 1
fi
if [ -n "$BAD_CHECKS" ]; then
    printf '%s' "$BAD_CHECKS"
    exit 1
fi
exit 0
