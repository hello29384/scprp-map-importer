#!/usr/bin/env bash
# Run the whole local-app GUI unittest suite on an ISOLATED X display.
#
# Contract
# --------
# * The test process only ever sees DISPLAY=:N (never the operator's :0).
# * The display server is Xvfb, which needs no parent X connection at all.
# * If no isolated display can be started, this script refuses to run.
# * One PNG of :N is captured before teardown; its path is printed.
#
# Why not Xephyr
# --------------
# Xephyr is an X server whose framebuffer must be drawn into a window on a
# parent X server; it cannot start headless (verified: "Xephyr cannot open
# host display. Is DISPLAY set?").  Using it here would put a window on :0
# and risk focus/clipboard interference with the operator, so it is not used.
# Xvfb is looked up on PATH first, then from GUI_TEST_XVFB; no machine-specific
# default is assumed. Set GUI_TEST_XVFB or put a system Xvfb on PATH.
#
# Usage
# -----
#   tests/run_gui_headless.sh
#   GUI_TEST_DISPLAY=97 tests/run_gui_headless.sh          # force display no.
#   GUI_TEST_SCREENSHOT=/tmp/shot.png tests/run_gui_headless.sh
#   PYTHON=/path/to/python tests/run_gui_headless.sh
#   GUI_TEST_XVFB=/path/to/Xvfb tests/run_gui_headless.sh

set -uo pipefail

die() { printf 'run_gui_headless: %s\n' "$*" >&2; exit 2; }

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
screen="${GUI_TEST_SCREEN:-1600x1000x24}"
python="${PYTHON:-python3}"
test_pattern="${GUI_TEST_PATTERN:-test_local_app.py}"
test_dir="${GUI_TEST_TEST_DIR:-tests}"

command -v xdpyinfo >/dev/null 2>&1 || die "xdpyinfo is required (install x11-utils/x11-apps)"
command -v import >/dev/null 2>&1 || die "ImageMagick 'import' is required for the screenshot"
command -v "$python" >/dev/null 2>&1 || die "python '$python' not found on PATH"

# --------------------------------------------------------- Xvfb only -------
# PATH first, then an explicit override; never a machine-specific default.
xvfb=""
if command -v Xvfb >/dev/null 2>&1; then
    xvfb="$(command -v Xvfb)"
elif [[ -n "${GUI_TEST_XVFB:-}" ]]; then
    xvfb="$GUI_TEST_XVFB"
fi
if [[ -z "$xvfb" || ! -x "$xvfb" ]]; then
    die "Xvfb not found on PATH${GUI_TEST_XVFB:+ (GUI_TEST_XVFB=$GUI_TEST_XVFB is not an executable)}. This runner refuses to fall back to :0 or to Xephyr. Install Xvfb or set GUI_TEST_XVFB to its path."
fi

# ---------------------------------------------------- display selection ----
# :0 is the operator's live desktop and is never a candidate.
# claim_display N reserves /tmp/.XN-lock EXCLUSIVELY (noclobber == O_CREAT|
# O_EXCL) and writes our pid. The check and the claim are one atomic syscall,
# so two runners can never both win the same or an adjacent display.
claim_display() {
    local n="$1"
    [[ -e "/tmp/.X${n}-lock" || -e "/tmp/.X11-unix/X${n}" ]] && return 1
    ( set -C; printf '%s\n' "$$" >"/tmp/.X${n}-lock" ) 2>/dev/null || return 1
    return 0
}

pick_display() {
    local n
    if [[ -n "${GUI_TEST_DISPLAY:-}" ]]; then
        n="${GUI_TEST_DISPLAY}"
        [[ "$n" =~ ^[0-9]+$ ]] || die "GUI_TEST_DISPLAY must be a bare number"
        [[ "$n" != "0" ]] || die "refusing to run tests on the operator's display :0"
        claim_display "$n" || die "display :${n} is already in use"
        echo "$n"; return 0
    fi
    # Prefer the conventional :97; scan for the next free isolated display.
    if claim_display 97; then
        echo 97; return 0
    fi
    for n in $(seq 90 299); do
        [[ "$n" == "0" ]] && continue
        claim_display "$n" && { echo "$n"; return 0; }
    done
    die "no free isolated display found (90..299)"
}

num="$(pick_display)"
[[ -n "$num" ]] || die "could not allocate an isolated display (refusing to fall back to :0)"
[[ "$num" != "0" ]] || die "refusing to run tests on the operator's display :0"
display=":${num}"
workdir="${GUI_TEST_WORKDIR:-$(mktemp -d "${TMPDIR:-/tmp}/gui-headless.XXXXXX")}"
mkdir -p "$workdir"
server_log="$workdir/xvfb.log"

# --------------------------------------------------------------- cleanup ---
server_pid=""
cleanup() {
    local rc=$?
    trap - EXIT INT TERM
    if [[ -n "$server_pid" ]] && kill -0 "$server_pid" 2>/dev/null; then
        kill "$server_pid" 2>/dev/null || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            kill -0 "$server_pid" 2>/dev/null || break
            sleep 0.1
        done
        kill -9 "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
    # Release the display claimed by pick_display along with any lock/socket
    # Xvfb left behind. Only remove the lock if we wrote it (it holds our pid).
    if [[ -e "/tmp/.X${num}-lock" ]] && [[ "$(cat "/tmp/.X${num}-lock" 2>/dev/null)" == "$$" ]]; then
        rm -f "/tmp/.X${num}-lock" 2>/dev/null || true
    fi
    rm -f "/tmp/.X${num}-lock" "/tmp/.X11-unix/X${num}" 2>/dev/null || true
    exit "$rc"
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------- start ----
printf 'run_gui_headless: xvfb=%s display=%s screen=%s\n' "$xvfb" "$display" "$screen"
printf 'run_gui_headless: ambient DISPLAY=%s (never passed to the test process)\n' "${DISPLAY:-<unset>}"

"$xvfb" "$display" -screen 0 "$screen" -nolisten tcp -ac \
    >"$server_log" 2>&1 &
server_pid=$!

# ---------------------------------------------------------- wait for X -----
deadline=$((SECONDS + 20))
until DISPLAY="$display" xdpyinfo >/dev/null 2>&1; do
    if ! kill -0 "$server_pid" 2>/dev/null; then
        cat "$server_log" >&2
        die "Xvfb on $display exited before becoming ready"
    fi
    if (( SECONDS >= deadline )); then
        cat "$server_log" >&2
        die "timed out waiting for Xvfb on $display"
    fi
    sleep 0.1
done

# --------------------------------------------------------------- tests -----
cd "$repo_root"
rc=0
DISPLAY="$display" "$python" -m unittest discover -s "$test_dir" \
    -p "$test_pattern" -v || rc=$?

# ---------------------------------------------------------- screenshot -----
shot="${GUI_TEST_SCREENSHOT:-$workdir/gui-root-${num}.png}"
mkdir -p "$(dirname "$shot")"
if ! DISPLAY="$display" import -window root -silent "$shot"; then
    printf 'run_gui_headless: WARNING: screenshot failed; Xvfb log follows\n' >&2
    cat "$server_log" >&2
    [[ "$rc" -ne 0 ]] || rc=1
fi

printf 'run_gui_headless: unittest exit=%s\n' "$rc"
printf 'run_gui_headless: screenshot=%s\n' "$shot"
printf 'run_gui_headless: server log=%s\n' "$server_log"
exit "$rc"
