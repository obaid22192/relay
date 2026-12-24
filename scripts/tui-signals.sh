#!/bin/sh
# Linux: `rly tui` in a pseudo-terminal ends when it is told to (SIGTERM, SIGHUP, Ctrl+C), also
# when the signal arrives while it has handed the terminal to an attached agent, and leaves the
# terminal as it found it. A SIGINT never ends it (during an attach it belongs to the session,
# otherwise it only redraws), and pasted text opens nothing.
#
# usage: sh scripts/tui-signals.sh [BIN_DIR]     (builds `rly` when BIN_DIR is left out)
# Exit status: 0 all checks passed, 1 a check failed, 2 the test could not be set up.
#
# No real agent is started: the agent is a dry run, and `claude` on the dashboard's PATH is a
# script that waits to be told to leave.

set -u

root=$(cd "$(dirname "$0")/.." && pwd) || exit 2
bin=${1:-}
if [ -z "$bin" ]; then
    (cd "$root" && cargo build -q -p rly-cli) || exit 2
    bin=$root/target/debug
fi
bin=$(cd "$bin" && pwd) || exit 2
rly=$bin/rly
[ -x "$rly" ] || { echo "setup: no rly in $bin" >&2; exit 2; }
script --version 2>/dev/null | grep -q util-linux || { echo "setup: needs util-linux script(1)" >&2; exit 2; }

work=$(mktemp -d) || exit 2
repo=$work/repo
daemon=
cleanup() {
    [ -n "${busy:-}" ] && kill "$busy" 2>/dev/null
    [ -n "${responder:-}" ] && kill "$responder" 2>/dev/null
    for pidfile in "$work"/*/pid; do
        [ -s "$pidfile" ] && kill -KILL "$(cat "$pidfile")" 2>/dev/null
    done
    : >"$work/release" 2>/dev/null
    if [ -n "$daemon" ]; then
        (cd "$repo" && "$rly" daemon stop >/dev/null 2>&1)
        kill "$daemon" 2>/dev/null
        wait "$daemon" 2>/dev/null
    fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
# A dashboard that has already exited must fail a check, not kill this script when it types.
trap '' PIPE

mkdir -p "$repo" "$work/bin" || exit 2
cat >"$work/bin/claude" <<EOF
#!/bin/sh
: >"$work/attached"
while [ ! -e "$work/release" ]; do sleep 0.1; done
EOF
chmod +x "$work/bin/claude"

# What runs inside the pseudo-terminal. It outlives the dashboard to look at the terminal after it.
cat >"$work/inner.sh" <<'EOF'
case_dir=$1
rly=$2
cd "$3" || exit 2
# A handler rather than `trap ''`, which the programs started here would inherit.
trap : INT
stty rows 40 cols 120
tty >"$case_dir/tty"
stty -g >"$case_dir/before"
sh -c 'echo $$ >"$1/pid"; exec "$2" tui' _ "$case_dir" "$rly"
echo $? >"$case_dir/status"
stty -g >"$case_dir/after"
EOF

(
    cd "$repo" &&
        git init -q &&
        git config user.email qa@relay.local &&
        git config user.name qa &&
        git commit -q --allow-empty -m init &&
        "$rly" init >/dev/null
) || exit 2
(cd "$repo" && exec "$rly" daemon serve --port 0 >"$work/daemon.log" 2>&1) &
daemon=$!

# wait_for SECONDS COMMAND...: until the command succeeds.
wait_for() {
    tries=$(($1 * 20))
    shift
    while ! "$@" >/dev/null 2>&1; do
        tries=$((tries - 1))
        [ "$tries" -gt 0 ] || return 1
        sleep 0.05
    done
}
gone() { ! kill -0 "$1" 2>/dev/null; }
raw_mode() { stty -F "$(cat "$1/tty")" -a | grep -q -- '-icanon'; }
drawn() { grep -q 'probe' "$1/output"; }

wait_for 20 test -s "$repo/.relay/daemon.json" || { cat "$work/daemon.log" >&2; exit 2; }
(cd "$repo" && "$rly" run --cli claude --dry-run --name probe "hello" >/dev/null) || exit 2

failed=0
check() {
    # check CASE WHAT STATUS
    if [ "$3" -eq 0 ]; then
        echo "CHECK $1: $2: True"
    else
        echo "CHECK $1: $2: False"
        failed=$((failed + 1))
    fi
}

esc=$(printf '\033')
# The last time the program set or reset private mode $2, as `h` (set) or `l` (reset).
last_mode() { grep -ao "$esc\[?$2[hl]" "$1/output" | tail -n 1 | sed 's/.*\(.\)$/\1/'; }

# How often the dashboard has taken the alternate screen.
screens() { grep -ao "$esc\[?1049h" "$1/output" | wc -l; }

# script(1) records what is written to the terminal but answers nothing. Should the dashboard ask
# where the cursor is, reply as a terminal would.
answer_queries() {
    answered=0
    while :; do
        asked=$(grep -ao "$esc\[6n" "$1/output" 2>/dev/null | wc -l)
        while [ "$answered" -lt "$asked" ]; do
            printf '\033[1;1R' >&3
            answered=$((answered + 1))
        done
        sleep 0.05
    done
}

# squeeze: start the next terminal, with all that runs in it, on one processor that a busy loop
# also wants, where the system allows it. unsqueeze ends that.
busy=
pin=
squeeze() {
    command -v taskset >/dev/null 2>&1 || return 0
    pin="taskset -c 0"
    $pin sh -c 'while :; do :; done' &
    busy=$!
}
unsqueeze() {
    [ -n "$busy" ] && kill "$busy" 2>/dev/null && wait "$busy" 2>/dev/null
    busy=
    pin=
}

# start CASE: the dashboard in a new pseudo-terminal; keys go to file descriptor 3.
start() {
    case_dir=$work/$1
    mkdir "$case_dir" || exit 2
    rm -f "$work/attached" "$work/release"
    mkfifo "$case_dir/keys" || exit 2
    PATH="$work/bin:$PATH" TERM=xterm-256color \
        $pin script -qfc "sh '$work/inner.sh' '$case_dir' '$rly' '$repo'" "$case_dir/output" \
        <"$case_dir/keys" >/dev/null 2>&1 &
    terminal=$!
    exec 3>"$case_dir/keys"
    answer_queries "$case_dir" &
    responder=$!
    wait_for 15 test -s "$case_dir/pid" && wait_for 15 raw_mode "$case_dir" && wait_for 15 drawn "$case_dir"
    started=$?
    check "$1" "the dashboard is up, in raw mode" "$started"
    pid=$(cat "$case_dir/pid" 2>/dev/null || echo 0)
}

# attach_session CASE: press `a` and wait for the agent's program to have the terminal.
attach_session() {
    printf 'a' >&3
    wait_for 10 test -e "$work/attached"
    check "$1" "attached to the agent" $?
}

# finish CASE: the dashboard must be gone, and the terminal as it was.
finish() {
    wait_for 5 gone "$pid"
    ended=$?
    check "$1" "the dashboard ended" "$ended"
    if [ "$ended" -ne 0 ]; then
        kill -KILL "$pid" 2>/dev/null
    fi
    wait_for 5 test -s "$case_dir/after"
    status=$(cat "$case_dir/status" 2>/dev/null)
    [ "$status" = 0 ]
    check "$1" "exit status 0" $?
    if [ "$status" != 0 ]; then
        echo "  status $status; $(grep -ao 'error:[^[:cntrl:]]*\|panicked[^[:cntrl:]]*' "$case_dir/output" | head -n 3)"
    fi
    cmp -s "$case_dir/before" "$case_dir/after"
    check "$1" "terminal modes restored" $?
    [ "$(last_mode "$case_dir" 1049)" = l ]
    check "$1" "left the alternate screen" $?
    [ "$(last_mode "$case_dir" 25)" = h ]
    check "$1" "cursor shown" $?
    [ "$(last_mode "$case_dir" 2004)" != h ]
    check "$1" "bracketed paste off" $?
    kill "$responder" 2>/dev/null
    wait "$responder" 2>/dev/null
    exec 3>&-
    : >"$work/release"
    wait "$terminal" 2>/dev/null
}

for signal in TERM HUP; do
    name=sig$signal
    start "$name"
    kill -"$signal" "$pid"
    finish "$name"
done

start ctrl_c
printf '\003' >&3
finish ctrl_c

# A TERM or HUP during an attach ends the dashboard when the session ends, not before, and
# without drawing it again.
for signal in TERM HUP; do
    name=attached_sig$signal
    start "$name"
    attach_session "$name"
    drawn_before=$(screens "$case_dir")
    kill -"$signal" "$pid"
    sleep 1
    ! gone "$pid"
    check "$name" "the session keeps the terminal until it ends" $?
    : >"$work/release"
    finish "$name"
    [ "$(screens "$case_dir")" -eq "$drawn_before" ]
    check "$name" "the dashboard is not drawn again" $?
done

# A Ctrl+C during an attach belongs to the session: the dashboard comes back. Typed, it reaches
# the session too and ends it; sent to `rly` alone, the session goes on.
for how in typed sent; do
    name=attached_int_$how
    # A typed Ctrl+C reaches the session and `rly` together. On one busy processor `rly` is slow
    # to look at its own, which is when it must still not take it for one meant for itself.
    [ "$how" = typed ] && squeeze
    start "$name"
    attach_session "$name"
    if [ "$how" = typed ]; then
        printf '\003' >&3
    else
        kill -INT "$pid"
        sleep 1
        ! gone "$pid"
        check "$name" "the session goes on" $?
        : >"$work/release"
    fi
    wait_for 10 raw_mode "$case_dir"
    check "$name" "the dashboard is back" $?
    sleep 1
    ! gone "$pid"
    check "$name" "and stays" $?
    unsqueeze
    kill -TERM "$pid" 2>/dev/null
    finish "$name"
done

# A SIGINT outside an attach only redraws: in raw mode a typed Ctrl+C is a key, not a signal.
start sigINT
kill -INT "$pid"
sleep 1
! gone "$pid"
check sigINT "the dashboard stays" $?
raw_mode "$case_dir"
check sigINT "still in raw mode" $?
printf 'q' >&3
finish sigINT

# If another program turned raw mode off, Ctrl+C is a signal: it turns raw mode on again, and the
# next one is a key that quits.
start cooked
stty -F "$(cat "$case_dir/tty")" sane
printf '\003' >&3
wait_for 5 raw_mode "$case_dir"
check cooked "Ctrl+C turns raw mode on again" $?
! gone "$pid"
check cooked "the dashboard stays" $?
printf '\003' >&3
finish cooked

# A confirmation dialog ignores `q`, so `q` ends the dashboard only when no dialog is open.
start typed_g
printf 'g' >&3
sleep 1
printf 'q' >&3
sleep 1
! gone "$pid"
check typed_g "a typed \`g\` opens a dialog (the next check can tell)" $?
kill -TERM "$pid"
finish typed_g

start pasted_g
printf '\033[200~g\r\033[201~' >&3
sleep 1
printf 'q' >&3
finish pasted_g

if [ "$failed" -ne 0 ]; then
    echo "Summary: $failed check(s) failed"
    exit 1
fi
echo "Summary: all checks passed"
