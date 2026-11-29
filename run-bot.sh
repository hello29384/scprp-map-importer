#!/usr/bin/env bash
# Runs the bot and keeps it up to date: every POLL seconds it checks the
# remote branch, and when there are new commits it pulls, rebuilds and
# restarts the bot. A build that fails leaves the running bot alone. If the
# bot exits on its own, it is started again.
#
#   ./run-bot.sh                  run in the foreground (Ctrl+C stops both)
#   nohup ./run-bot.sh >/dev/null 2>&1 &    keep it running after logout
#
# Settings (environment variables):
#   POLL=60        seconds between checks for new commits
#   BRANCH=main    branch to follow
#
# Logs: run-bot.log (this script) and bot.log (the bot's own output).

set -u

cd "$(dirname "$(readlink -f "$0")")" || exit 1

POLL="${POLL:-60}"
BRANCH="${BRANCH:-main}"
BIN="target/release/bot"
LOG="run-bot.log"
BOT_LOG="bot.log"

# cargo installed by rustup lives here and isn't always on PATH for
# non-login shells.
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

log() { echo "[$(date '+%Y-%m-%d %H:%M:%S')] $*" | tee -a "$LOG"; }

# Only one copy at a time.
exec 9>".run-bot.lock"
if ! flock -n 9; then
    echo "run-bot.sh is already running here" >&2
    exit 1
fi

BOT_PID=""

start_bot() {
    log "starting bot ($(git rev-parse --short HEAD))"
    "./$BIN" >>"$BOT_LOG" 2>&1 &
    BOT_PID=$!
}

stop_bot() {
    [ -n "$BOT_PID" ] || return 0
    if kill -0 "$BOT_PID" 2>/dev/null; then
        log "stopping bot (pid $BOT_PID)"
        kill "$BOT_PID" 2>/dev/null
        # Give it 20 seconds to exit, then force it.
        for _ in $(seq 20); do
            kill -0 "$BOT_PID" 2>/dev/null || break
            sleep 1
        done
        kill -9 "$BOT_PID" 2>/dev/null
    fi
    wait "$BOT_PID" 2>/dev/null
    BOT_PID=""
}

build() {
    log "building"
    if cargo build --release -p bot >>"$LOG" 2>&1; then
        log "build ok"
        return 0
    fi
    log "build FAILED (see $LOG)"
    return 1
}

on_exit() {
    stop_bot
    log "run-bot.sh stopped"
    exit 0
}
trap on_exit INT TERM

log "run-bot.sh started: following origin/$BRANCH every ${POLL}s"
if ! build; then
    if [ -x "$BIN" ]; then
        log "using the previous build"
    else
        log "no bot binary to run; fix the build and start again"
        exit 1
    fi
fi
start_bot

while true; do
    # Sleep in the background so Ctrl+C / kill is handled at once.
    sleep "$POLL" &
    wait $!

    # Restart the bot if it died.
    if ! kill -0 "$BOT_PID" 2>/dev/null; then
        wait "$BOT_PID" 2>/dev/null
        log "bot exited (code $?); restarting in 5s"
        sleep 5
        start_bot
        continue
    fi

    # New commits?
    if ! git fetch --quiet origin "$BRANCH" 2>>"$LOG"; then
        log "git fetch failed"
        continue
    fi
    local_rev=$(git rev-parse HEAD)
    remote_rev=$(git rev-parse "origin/$BRANCH")
    [ "$local_rev" = "$remote_rev" ] && continue

    log "new commits: $(git log --oneline "$local_rev..$remote_rev" | wc -l) ($(git rev-parse --short "$remote_rev"))"
    if ! git pull --ff-only --quiet origin "$BRANCH" >>"$LOG" 2>&1; then
        log "git pull failed (local changes or diverged history?); bot left running"
        continue
    fi
    if build; then
        stop_bot
        start_bot
    else
        log "keeping the running bot; will retry on the next commit"
    fi
done
