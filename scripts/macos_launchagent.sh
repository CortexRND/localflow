#!/bin/bash
set -euo pipefail

LABEL=com.cortexrnd.localflow
AGENT="$HOME/Library/LaunchAgents/$LABEL.plist"
LOGS="$HOME/.localflow"
TARGET="gui/$(id -u)/$LABEL"
DOMAIN="gui/$(id -u)"
restart_rust=0

xml() {
    printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'
}

program() {
    plutil -extract ProgramArguments.0 raw -o - "$1" 2>/dev/null || true
}

# Native macOS bundles running the Rust runtime: the GPUI app (lf-desktop) and
# pre-upgrade AppKit bundles (lf-hub, kept here so upgrades/rollbacks stop them).
is_rust() { [[ "$1" == */Contents/MacOS/lf-hub || "$1" == */Contents/MacOS/lf-desktop ]]; }

skip_launchctl_notice() {
    echo "Skipping launchctl (LOCALFLOW_SKIP_LAUNCHCTL=1; installer testing only)."
}

# Is PID still a listed process?
pid_running() {
    ps -axww -o pid= -o comm= | awk -v pid="$1" '$1 == pid { found = 1 } END { exit !found }'
}

bootout() {
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
        launchctl bootout "$TARGET" >/dev/null 2>&1 || true
    fi
}

# bootout, then wait (bounded by launchd's default 20 s exit timeout, after
# which it kills the job) for the process the job was running to exit:
# `launchctl bootout` only signals it, and the app restart-rust starts next
# must not find the dictation lock still held -- e.g. by a Python runtime
# being replaced, which stop_rust neither signals nor waits for.
bootout_and_wait() {
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
        local pid attempt
        pid="$(job_pid)"
        bootout
        if [[ "$pid" =~ ^[0-9]+$ ]]; then
            for ((attempt=0; attempt<84; attempt++)); do
                pid_running "$pid" || break
                sleep 0.25
            done
        fi
    fi
}

# Clear a `launchctl disable` override (left by disable-autostart); otherwise
# launchd refuses to bootstrap the agent now and skips it at every login.
enable_agent() {
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" == 1 ]]; then
        return
    fi
    local enable_error
    if ! enable_error="$(launchctl enable "$TARGET" 2>&1)"; then
        echo "launchctl enable failed: $enable_error" >&2
        return 1
    fi
}

# PID of the process the loaded job is running, if any.
job_pid() {
    launchctl print "$TARGET" 2>/dev/null | awk '$1 == "pid" && $2 == "=" {print $3; exit}' || true
}

# stop-app: should the loaded login job be booted out before APP's processes
# are stopped? Decided from the loaded job as well as the agent file: on
# --uninstall (and a Python switch-back after start-at-login was turned off)
# the file is already gone while the job is still loaded, and a TERMed app
# would be respawned by launchd's KeepAlive.
stop_app_needs_bootout() {
    if [[ -f "$AGENT" && "$(program "$AGENT")" == "$APP"/* ]]; then return 0; fi
    local info loaded
    info="$(launchctl print "$TARGET" 2>/dev/null)" || return 1  # not loaded
    loaded="$(awk '{ sub(/^[ \t]+/, "") } index($0, "program = ") == 1 { print substr($0, 11); exit }' <<<"$info")"
    if [[ "$loaded" == "$APP"/* ]]; then return 0; fi
    # Loaded, no agent file to go by and no program line we can read: boot
    # it out rather than fight a respawn.
    [[ -z "$loaded" && ! -f "$AGENT" ]]
}

load_agent() {
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" == 1 ]]; then
        skip_launchctl_notice
        return
    fi
    enable_agent || return 1
    local bootstrap_error load_error
    if bootstrap_error="$(launchctl bootstrap "$DOMAIN" "$AGENT" 2>&1)"; then
        return
    fi
    if load_error="$(launchctl load -w "$AGENT" 2>&1)"; then
        return
    fi
    echo "launchctl bootstrap failed: $bootstrap_error; launchctl load fallback also failed: $load_error" >&2
    return 1
}

# PIDs of processes running any of the given executables (absolute paths).
pids_of() {
    ps -axww -o pid= -o comm= | while read -r pid executable; do
        for candidate in "$@"; do
            if [[ "$executable" == "$candidate" ]]; then printf '%s\n' "$pid"; break; fi
        done
    done
}

# Both sibling executables of one bundle: switching between lf-hub and
# lf-desktop must not leave the other app or its speech helper (the same
# executable run with --speech-helper) holding the LocalFlow locks.
STOP_EXES=()
# set_stop_exes APP [EXE...]
set_stop_exes() {
    STOP_EXES=("$1/Contents/MacOS/lf-hub" "$1/Contents/MacOS/lf-desktop")
    shift
    if [[ $# -gt 0 ]]; then STOP_EXES+=("$@"); fi
}

rust_pids() { pids_of "${STOP_EXES[@]}"; }

# TERM every process of STOP_EXES, wait (bounded), boot out the job unless
# told not to, then KILL. Fails when any survive.
stop_rust() {
    local pid attempt
    old_rust_pids="$(rust_pids)"
    for pid in $old_rust_pids; do kill -TERM "$pid" 2>/dev/null || true; done
    for ((attempt=0; attempt<75; attempt++)); do
        [[ -z "$(rust_pids)" ]] && break
        sleep 1
    done
    if [[ "${1:-}" != no-bootout ]]; then bootout_and_wait; fi
    for pid in $(rust_pids); do kill -KILL "$pid" 2>/dev/null || true; done
    for ((attempt=0; attempt<20; attempt++)); do
        [[ -z "$(rust_pids)" ]] && return 0
        sleep 0.1
    done
    echo "Could not stop running Rust LocalFlow processes: ${STOP_EXES[*]}" >&2
    return 1
}

verify_rust_pid() {
    local pid old_pid current_pid attempt fresh
    for ((attempt=0; attempt<50; attempt++)); do
        pid="$(job_pid)"
        if [[ "$pid" =~ ^[0-9]+$ ]]; then
            fresh=1
            for old_pid in $old_rust_pids; do
                if [[ "$pid" == "$old_pid" ]]; then fresh=0; fi
            done
            if [[ "$fresh" == 1 ]]; then
                for current_pid in $(pids_of "$EXE"); do
                    if [[ "$current_pid" == "$pid" ]]; then
                        echo "Restarted Rust LocalFlow (PID $pid)"
                        return 0
                    fi
                done
            fi
        fi
        sleep 0.1
    done
    echo "Rust LaunchAgent did not start a new LocalFlow process: $EXE" >&2
    return 1
}

case "${1:-}" in
    uninstall)
        rm -f "$AGENT"
        bootout
        exit 0
        ;;
    disable-autostart)
        # Opting out of start on login from the running app (setup): remove the
        # agent and disable its label so launchd does not start it at the next
        # login, but never boot out the job -- it may be running the caller.
        rm -f "$AGENT"
        if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]] \
            && ! disable_error="$(launchctl disable "$TARGET" 2>&1)"; then
            echo "Warning: launchctl disable failed ($disable_error); the agent file was removed, so LocalFlow will not start on login." >&2
        fi
        echo "Disabled start on login: $AGENT"
        exit 0
        ;;
    restore-python)
        # A normal Python installation does not opt the user into autostart.
        [[ -f "$AGENT" ]] && is_rust "$(program "$AGENT")" || exit 0
        runtime=python
        ;;
    stop-app)
        # Stop a bundle before it is replaced or removed: boot out the login
        # job when its program (per the loaded job or the agent file) is
        # inside APP, then end both of the bundle's executables (TERM,
        # bounded wait, KILL).
        APP="${2:-}"
        APP="${APP%/}"
        if [[ "$APP" != /*.app ]]; then
            echo "stop-app needs an absolute path to a .app bundle: ${2:-}" >&2
            exit 2
        fi
        if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" == 1 ]]; then
            skip_launchctl_notice
            exit 0
        fi
        if stop_app_needs_bootout; then
            bootout
        fi
        set_stop_exes "$APP"
        stop_rust no-bootout || exit 1
        echo "Stopped LocalFlow: $APP"
        exit 0
        ;;
    install-rust) runtime=rust ;;
    restart-rust) runtime=rust; restart_rust=1 ;;
    *) echo "Usage: $0 install-rust EXE [RUNNING_PID] | restart-rust EXE | restore-python EXE | stop-app APP | disable-autostart | uninstall" >&2; exit 2 ;;
esac

EXE="${2:?runtime executable required}"
[[ "$EXE" == /* && -x "$EXE" ]] || { echo "Runtime executable is missing or not absolute: $EXE" >&2; exit 1; }
# install-rust from the running app passes its own PID: that process must keep
# running, and loading the agent now would start a second copy (RunAtLoad).
CALLER_PID="${3:-}"
if [[ -n "$CALLER_PID" && ( "$runtime" != rust || "$restart_rust" == 1 || ! "$CALLER_PID" =~ ^[0-9]+$ ) ]]; then
    echo "RUNNING_PID is only valid as a number for install-rust: $CALLER_PID" >&2
    exit 2
fi
# The GPUI app starts hidden at login; the legacy Hub takes no arguments.
# (A scalar, not an array: macOS /bin/bash 3.2 rejects empty arrays under -u.)
login_arg=""
if [[ "$EXE" == */Contents/MacOS/lf-desktop ]]; then login_arg=--background; fi
agent_matches() {
    [[ -f "$AGENT" && "$(program "$AGENT")" == "$EXE" ]] || return 1
    [[ "$(plutil -extract ProgramArguments.1 raw -o - "$AGENT" 2>/dev/null || true)" == "$login_arg" ]]
}
login_xml=""
if [[ -n "$login_arg" ]]; then login_xml="<string>$login_arg</string>"; fi
if [[ "$runtime" == rust && "$restart_rust" == 0 ]] && agent_matches; then
    # Do not boot out the Hub that is currently enabling its own login agent.
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" == 1 ]] || launchctl print "$TARGET" >/dev/null 2>&1; then
        echo "Rust LaunchAgent already installed: $AGENT"
        exit 0
    fi
fi
mkdir -p "$(dirname "$AGENT")" "$LOGS"
previous="$(mktemp "${AGENT}.previous.XXXXXX")"
pending="$(mktemp "${AGENT}.pending.XXXXXX")"
trap 'rm -f "$previous" "$pending"' EXIT
had_agent=0
if [[ -f "$AGENT" ]]; then
    cp -p "$AGENT" "$previous"
    had_agent=1
    if is_rust "$(program "$AGENT")"; then
        if [[ "$runtime" == python ]]; then cp -p "$AGENT" "$AGENT.rust.bak"; fi
    else
        cp -p "$AGENT" "$AGENT.python.bak"
    fi
fi

if [[ "$runtime" == python && -f "$AGENT.python.bak" ]] \
    && [[ "$(plutil -extract Label raw -o - "$AGENT.python.bak")" == "$LABEL" ]] \
    && ! is_rust "$(program "$AGENT.python.bak")" \
    && [[ -x "$(program "$AGENT.python.bak")" ]]; then
    cp -p "$AGENT.python.bak" "$pending"
else
    cat >"$pending" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$LABEL</string>
<key>ProgramArguments</key><array><string>$(xml "$EXE")</string>$login_xml</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>LimitLoadToSessionType</key><string>Aqua</string>
<key>StandardOutPath</key><string>$(xml "$LOGS/agent.out.log")</string>
<key>StandardErrorPath</key><string>$(xml "$LOGS/agent.err.log")</string>
</dict></plist>
EOF
fi
plutil -lint "$pending"
if [[ "$restart_rust" == 1 && "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
    set_stop_exes "${EXE%/Contents/MacOS/*}" "$EXE"
    stop_rust
elif [[ -n "$CALLER_PID" && "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 && "$(job_pid)" == "$CALLER_PID" ]]; then
    : # The loaded job is running the caller; booting it out would quit it.
else
    bootout
fi
mv -f "$pending" "$AGENT"
if [[ -n "$CALLER_PID" ]]; then
    # The caller is already running; launchd loads the agent at the next login.
    # A failure restores the previous file but never boots out or loads a job.
    if ! enable_agent; then
        if [[ "$had_agent" == 1 ]]; then cp -p "$previous" "$AGENT"; else rm -f "$AGENT"; fi
        exit 1
    fi
elif ! load_agent; then
    bootout
    if [[ "$had_agent" == 1 ]]; then
        cp -p "$previous" "$AGENT"
        load_agent || true
    else
        rm -f "$AGENT"
    fi
    exit 1
fi
if [[ "$restart_rust" == 1 && "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
    # bootstrap (RunAtLoad) may already have started a copy that kickstart -k
    # now ends; that dying copy is not the restarted process.
    old_rust_pids="$old_rust_pids $(pids_of "$EXE")"
    launchctl kickstart -k "$TARGET"
    verify_rust_pid
fi
echo "Installed $runtime LaunchAgent: $AGENT"
