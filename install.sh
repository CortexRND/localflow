#!/bin/bash
set -euo pipefail

# The release a default install downloads and verifies. Keep synchronized
# with package metadata and the other release launchers.
LOCALFLOW_RELEASE="v0.2.7"
LOCALFLOW_VERSION="${LOCALFLOW_RELEASE#v}"
# Default installs trust only checksum-verified release archives (checked
# against SHA256SUMS / SHA256SUMS-gpui-preview). There is deliberately no
# pinned git commit: a release is tagged on the merge commit that contains
# this file, so that commit's hash cannot be written into this file in advance.
# LOCALFLOW_RELEASE_BASE_URL is for testing only: it points the verified
# download at another copy of the release assets (e.g. a file:// directory).
RELEASE_BASE_URL="${LOCALFLOW_RELEASE_BASE_URL:-https://github.com/CortexRND/localflow/releases/download/$LOCALFLOW_RELEASE}"

# The small local cleanup model provisioned by default.
DEFAULT_OLLAMA_MODEL="qwen2.5:1.5b"

usage() {
    cat <<EOF
Usage: install.sh [--no-ollama] [--ollama-model <tag>] [--no-launch] [--no-system-deps] [--uninstall] [--rollback] [--help]

Install LocalFlow (native Rust GPUI desktop app, CLI and MCP server) on macOS
or Linux. Piped installs store release metadata in ~/.localflow/app.

Options:
  --no-ollama       Do not install or start Ollama, or pull a cleanup model
  --with-ollama     Install and start Ollama (the default; kept for
                    compatibility)
  --ollama-model <tag>
                    Ollama cleanup model to pull (default: $DEFAULT_OLLAMA_MODEL)
  --no-launch       Do not open LocalFlow after installation
  --no-system-deps  Skip Linux package-manager installs
  --uninstall       Remove installed LocalFlow app bundles/binaries, backups
                    and LaunchAgent (macOS); user data in ~/.localflow is kept
  --rollback        Swap the installed LocalFlow app with the backup kept by
                    the previous install (run again to undo); works offline
  -h, --help        Show this help

Environment:
  LOCALFLOW_RUNTIME        rust (the only supported runtime; Python is retired)
  LOCALFLOW_UI             gpui (default and only supported native UI)
  LOCALFLOW_APP_ARCHIVE    Absolute path of a LocalFlow-<ver>-macos-<arch>.tar.gz
                           (macOS) or LocalFlow-Preview-<ver>-linux-x86_64.tar.gz
                           (Linux) archive (with its .sha256 beside it) to
                           install instead of downloading; not release-verified
  LOCALFLOW_NO_OLLAMA=1    Same as --no-ollama
  LOCALFLOW_WITH_OLLAMA=1  Same as --with-ollama
  LOCALFLOW_OLLAMA_MODEL   Same as --ollama-model
  LOCALFLOW_NO_LAUNCH=1    Same as --no-launch
  LOCALFLOW_HOME           Managed source/metadata location (default ~/.localflow/app)
  LOCALFLOW_REPO_URL       Git repository URL or local path (LOCALFLOW_REF git
                           installs only)
  LOCALFLOW_REF            Git ref to build and install instead of the pinned
                           release $LOCALFLOW_RELEASE. A custom ref is NOT
                           checksum-verified.
  LOCALFLOW_RELEASE_BASE_URL
                           Testing only: alternative location of the release
                           assets (archives, SHA256SUMS, SHA256SUMS-gpui-preview)

On macOS, the installer downloads LocalFlow-$LOCALFLOW_VERSION-macos-<arch>.tar.gz
from the $LOCALFLOW_RELEASE release, verifies its SHA-256 against SHA256SUMS,
and installs ~/Applications/LocalFlow.app (macOS 13 or later, no developer
tools needed). The previous app and login agent are kept in
~/.localflow/app-backup for --rollback.

On Linux (x86_64), the installer downloads
LocalFlow-Preview-$LOCALFLOW_VERSION-linux-x86_64.tar.gz, verifies its SHA-256
against SHA256SUMS-gpui-preview and its MANIFEST.json, installs into
~/.local/share/localflow-preview, and links lf-desktop, lf, localflow-mcp and
localflow-preview into ~/.local/bin.

An install from a local git checkout or LOCALFLOW_REF builds the package from
that source via scripts/build_gpui_package.sh (requires Rust and CMake; full
Xcode on macOS) unless LOCALFLOW_APP_ARCHIVE is set.

By default the installer also installs and starts Ollama and pulls the
$DEFAULT_OLLAMA_MODEL cleanup model. Any failure there (offline, no Homebrew,
no sudo) only prints a warning: LocalFlow is installed either way, and
cleanup can be set up later in the app.
EOF
}

WITH_OLLAMA=1
OLLAMA_MODEL="${LOCALFLOW_OLLAMA_MODEL:-$DEFAULT_OLLAMA_MODEL}"
NO_LAUNCH=0
NO_SYSTEM_DEPS=0
UNINSTALL=0
ROLLBACK=0
RUNTIME="${LOCALFLOW_RUNTIME-rust}"
case "$RUNTIME" in
    rust) ;;
    python)
        echo "Invalid LOCALFLOW_RUNTIME: python (the Python runtime has been retired; LocalFlow is pure Rust)." >&2
        exit 2
        ;;
    *)
        echo "Invalid LOCALFLOW_RUNTIME: $RUNTIME (expected rust)." >&2
        exit 2
        ;;
esac
OS="$(uname -s)"
if [[ "${LOCALFLOW_NO_OLLAMA:-0}" == "1" ]]; then
    WITH_OLLAMA=0
fi
if [[ "${LOCALFLOW_WITH_OLLAMA:-0}" == "1" ]]; then
    WITH_OLLAMA=1
fi
if [[ "${LOCALFLOW_NO_LAUNCH:-0}" == "1" ]]; then
    NO_LAUNCH=1
fi

# Options apply in order, so the last of --no-ollama / --with-ollama wins.
while [[ $# -gt 0 ]]; do
    case "$1" in
        --with-ollama) WITH_OLLAMA=1 ;;
        --no-ollama) WITH_OLLAMA=0 ;;
        --ollama-model)
            if [[ $# -lt 2 || -z "$2" || "$2" == -* ]]; then
                echo "--ollama-model needs a model tag (e.g. $DEFAULT_OLLAMA_MODEL)." >&2
                usage >&2
                exit 2
            fi
            OLLAMA_MODEL="$2"
            shift
            ;;
        --ollama-model=*)
            OLLAMA_MODEL="${1#--ollama-model=}"
            if [[ -z "$OLLAMA_MODEL" ]]; then
                echo "--ollama-model needs a model tag (e.g. $DEFAULT_OLLAMA_MODEL)." >&2
                usage >&2
                exit 2
            fi
            ;;
        --no-launch) NO_LAUNCH=1 ;;
        --no-system-deps) NO_SYSTEM_DEPS=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --rollback) ROLLBACK=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

# Native desktop UI installed by the Rust runtime: the GPUI app (lf-desktop).
UI="${LOCALFLOW_UI-gpui}"
if [[ "$UNINSTALL" != 1 && "$ROLLBACK" != 1 ]]; then
    case "$UI" in
        gpui) ;;
        *) echo "Invalid LOCALFLOW_UI: $UI (expected gpui; the legacy AppKit app has been retired)." >&2; exit 2 ;;
    esac
fi
if [[ "$UNINSTALL" == 1 && "$ROLLBACK" == 1 ]]; then
    echo "--uninstall and --rollback cannot be combined." >&2
    exit 2
fi

if [[ -n "${LOCALFLOW_REF:-}" ]]; then
    echo "Warning: LOCALFLOW_REF=$LOCALFLOW_REF is a custom ref; its source is not checksum-verified." >&2
fi

GIT_REF_INSTALLED=0

# --- The macOS app (~/Applications/LocalFlow.app) ------------------------------
# One transactional routine installs the native GPUI app (lf-desktop): stage
# beside the destination, stop the running app, swap, restart the login agent,
# and on any failure put the previous bundle and agent back. The replaced bundle
# and agent are kept in ~/.localflow/app-backup for --rollback.
APP_DIR="$HOME/Applications"
APP="$APP_DIR/LocalFlow.app"
APP_ID=com.cortexrnd.localflow.app
AGENT_LABEL=com.cortexrnd.localflow
AGENT_PLIST="$HOME/Library/LaunchAgents/$AGENT_LABEL.plist"
APP_BACKUP="$HOME/.localflow/app-backup"
PREVIEW_APP="$APP_DIR/LocalFlow Preview.app"
PREVIEW_ID=com.cortexrnd.localflow.desktop-preview
PERMISSIONS_NOTE="macOS may ask again for Microphone, Accessibility and Input Monitoring because the app's signature changed. If the hotkey or paste still fails, remove the old LocalFlow entry in System Settings > Privacy & Security and add it again."

# --- The Linux app (~/.local/share/localflow-preview) --------------------------
LINUX_ROOT="localflow-preview"
LINUX_PARENT="$HOME/.local/share"
LINUX_DEST="$LINUX_PARENT/$LINUX_ROOT"
LINUX_BIN_DIR="$HOME/.local/bin"
LINUX_APPS_DIR="$HOME/.local/share/applications"
LINUX_DESKTOP="$LINUX_APPS_DIR/localflow.desktop"
LINUX_DESKTOP_MARKER="X-LocalFlow-Installer=true"
LINUX_BACKUP="$HOME/.localflow/linux-backup"
PREVIEW_SUMS_NAME="SHA256SUMS-gpui-preview"

app_die() {
    echo "$*" >&2
    exit 1
}

# Print key $2 (dotted path) of property list $1 (empty when missing or
# unreadable). `plutil -extract ... raw` needs macOS 12; older systems fall
# back to PlistBuddy, which takes the same path with colons.
plist_value() {
    local buddy=/usr/libexec/PlistBuddy
    if plutil -extract "$2" raw -o - "$1" 2>/dev/null; then return 0; fi
    [[ -x "$buddy" ]] || buddy="$(command -v PlistBuddy 2>/dev/null || true)"
    if [[ -n "$buddy" ]]; then
        "$buddy" -c "Print :${2//./:}" "$1" 2>/dev/null || true
    fi
}

# The default app's macOS floor (its LSMinimumSystemVersion may be higher when
# a bundled library needs it; check_app_bundle compares the real value).
DEFAULT_APP_MIN_MACOS=13.0

# Stop before downloading anything on a Mac below the default app's floor.
require_default_app_macos() {
    local system
    system="$(sw_vers -productVersion 2>/dev/null || true)"
    if [[ "$system" =~ ^[0-9]+(\.[0-9]+)*$ ]] && version_lt "$system" "$DEFAULT_APP_MIN_MACOS"; then
        app_die "LocalFlow needs macOS $DEFAULT_APP_MIN_MACOS or later; this Mac runs $system. Nothing was changed."
    fi
}

# Succeed when dotted version $1 is lower than dotted version $2.
version_lt() {
    local IFS=. i x y
    local -a a b
    read -r -a a <<<"$1"
    read -r -a b <<<"$2"
    for ((i = 0; i < 4; i++)); do
        x="${a[i]:-0}"
        y="${b[i]:-0}"
        if ((10#$x < 10#$y)); then return 0; fi
        if ((10#$x > 10#$y)); then return 1; fi
    done
    return 1
}

# Directory of this install.sh when it runs from a file (not piped).
own_dir() {
    local src="${BASH_SOURCE[0]:-}"
    [[ -n "$src" && -f "$src" ]] || return 1
    (cd -- "$(dirname -- "$src")" && pwd)
}

# How to run --rollback later: the release source's installer when installed
# there, else this script's own path, else a generic hint.
rollback_command() {
    local dir
    if [[ -f "$HOME/.localflow/app/install.sh" ]]; then
        echo "bash ~/.localflow/app/install.sh --rollback"
    elif dir="$(own_dir)"; then
        echo "bash \"$dir/$(basename -- "${BASH_SOURCE[0]}")\" --rollback"
    else
        echo "bash install.sh --rollback (with LocalFlow's install.sh)"
    fi
}

# Print the newest login-agent helper available: this installer's own copy,
# then the live app's, then the backup's. Older helpers (pre-v0.2.6 bundles)
# lack stop-app and the lf-desktop rules, so they are skipped.
newest_helper() {
    local dir="" candidate
    dir="$(own_dir)" || dir=""
    for candidate in ${dir:+"$dir/scripts/macos_launchagent.sh"} \
        "$APP/Contents/Resources/macos_launchagent.sh" \
        "$APP_BACKUP/LocalFlow.app/Contents/Resources/macos_launchagent.sh"; do
        if [[ -f "$candidate" ]] && grep -q 'stop-app)' "$candidate"; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

# Refuse (changing nothing) a destination that is not LocalFlow's own bundle.
refuse_foreign_app() {
    [[ -e "$APP" || -L "$APP" ]] || return 0
    if [[ -L "$APP" || ! -d "$APP" ]]; then
        app_die "Refusing to replace $APP: it is not an app bundle directory. Nothing was changed; move it away and rerun."
    fi
    if [[ "$(plist_value "$APP/Contents/Info.plist" CFBundleIdentifier)" != "$APP_ID" ]]; then
        app_die "Refusing to replace $APP: its bundle identifier is not $APP_ID. Nothing was changed; move it away and rerun."
    fi
}

# Start the installed app's login agent (contract C5).
restart_app_agent() {
    local helper="$1" app_exe="$2"
    bash "$helper" restart-rust "$HOME/Applications/LocalFlow.app/Contents/MacOS/$app_exe"
}

# Load $AGENT_PLIST, best effort. Clear a `launchctl disable` override first
# (turning start at login off leaves one; launchd then refuses to bootstrap
# the agent and skips it at every login), and fall back to `launchctl load -w`
# as scripts/macos_launchagent.sh does.
load_agent_file() {
    launchctl enable "gui/$(id -u)/$AGENT_LABEL" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$(id -u)" "$AGENT_PLIST" >/dev/null 2>&1 \
        || launchctl load -w "$AGENT_PLIST" >/dev/null 2>&1 || true
}

# Load the current agent again, best effort: a failed stop-app may already
# have booted out the login job.
reload_agent() {
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 && -f "$AGENT_PLIST" ]]; then
        load_agent_file
    fi
}

# Put back the agent file saved as $1 (or remove the agent when $1 is absent)
# and reload it, best effort.
restore_agent_file() {
    local saved="$1"
    if [[ -f "$saved" ]]; then
        mkdir -p "$(dirname "$AGENT_PLIST")"
        cp -p "$saved" "$AGENT_PLIST" || return 1
    else
        rm -f "$AGENT_PLIST"
    fi
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
        launchctl bootout "gui/$(id -u)/$AGENT_LABEL" >/dev/null 2>&1 || true
        if [[ -f "$AGENT_PLIST" ]]; then
            load_agent_file
        fi
    fi
}

# After a failed swap in staging directory $1: move the new bundle out, put the
# previous bundle and agent back, and exit 1. If restoring fails, keep $1 and
# print where the previous install is and how to restore it by hand.
restore_previous_app() {
    local work="$1" ok=1
    if [[ -e "$APP" || -L "$APP" ]]; then
        mv "$APP" "$work/failed.app" 2>/dev/null || ok=0
    fi
    if [[ "$ok" == 1 && -e "$work/previous.app" ]]; then
        mv "$work/previous.app" "$APP" || ok=0
    fi
    if [[ "$ok" == 1 ]]; then
        restore_agent_file "$work/agent.plist" || ok=0
    fi
    if [[ "$ok" == 1 ]]; then
        rm -rf "$work"
        app_die "Could not install the new LocalFlow app; the previous app and login agent were restored."
    fi
    echo "Could not install the new LocalFlow app, and restoring the previous one failed." >&2
    if [[ -e "$work/previous.app" ]]; then
        echo "The previous app is at: $work/previous.app" >&2
        echo "Restore it with: rm -rf \"$APP\" && mv \"$work/previous.app\" \"$APP\"" >&2
    fi
    if [[ -f "$work/agent.plist" ]]; then
        echo "The previous login agent is at: $work/agent.plist" >&2
        echo "Restore it with: cp \"$work/agent.plist\" \"$AGENT_PLIST\"" >&2
    fi
    exit 1
}

# Replace ~/.localflow/app-backup with what staging directory $1 holds
# (previous.app, agent.plist, preview.app); entries missing from $1 are not
# carried over, so the backup always describes one earlier install.
publish_app_backup() {
    local work="$1" next=""
    if mkdir -p "$(dirname "$APP_BACKUP")" \
        && next="$(mktemp -d "$(dirname "$APP_BACKUP")/.app-backup.XXXXXX")" \
        && { [[ ! -e "$work/previous.app" ]] || mv "$work/previous.app" "$next/LocalFlow.app"; } \
        && { [[ ! -f "$work/agent.plist" ]] || mv "$work/agent.plist" "$next/$AGENT_LABEL.plist"; } \
        && { [[ ! -e "$work/preview.app" ]] || mv "$work/preview.app" "$next/LocalFlow Preview.app"; } \
        && rm -rf "$APP_BACKUP" \
        && mv "$next" "$APP_BACKUP"; then
        return 0
    fi
    echo "The new LocalFlow app is installed, but the previous app could not be moved to $APP_BACKUP." >&2
    echo "It is still in: $work${next:+ (or $next)}" >&2
    exit 1
}

# Install the bundle staged as $1/LocalFlow.app (staging directory $1, a
# sibling of $APP) whose executable is $2. Exits 1 on failure with the previous
# app and agent restored.
swap_in_app() {
    local work="$1" app_exe="$2" helper stop_helper="" had_app=0 preview_owned=0
    helper="$work/macos_launchagent.sh"
    cp "$work/LocalFlow.app/Contents/Resources/macos_launchagent.sh" "$helper" \
        || { rm -rf "$work"; app_die "The new LocalFlow app has no login-agent helper; nothing was changed."; }
    # (A subshell, so a refusal still removes the staged app.)
    ( refuse_foreign_app ) || { rm -rf "$work"; exit 1; }
    # stop-app is new in v0.2.6: an older staged helper (LOCALFLOW_REF of an
    # earlier release) lacks it. Then use the newest helper that has it (copied,
    # since the live app's copy moves below); with none, the old helper's
    # restart-rust stops the previous native app after the swap.
    if grep -q 'stop-app)' "$helper"; then
        stop_helper="$helper"
    elif stop_helper="$(newest_helper)"; then
        cp "$stop_helper" "$work/stop_launchagent.sh" \
            || { rm -rf "$work"; app_die "Could not copy the login-agent helper; nothing was changed."; }
        stop_helper="$work/stop_launchagent.sh"
    else
        stop_helper=""
    fi
    # The old native app (and its speech helper) must exit before its bundle
    # moves. From here on, a failure before the swap reloads the stopped app's
    # login agent.
    if [[ -e "$APP" && -n "$stop_helper" ]] && ! bash "$stop_helper" stop-app "$APP"; then
        rm -rf "$work"
        reload_agent
        app_die "Could not stop the running LocalFlow app; nothing was changed (its login agent was reloaded). Quit LocalFlow and rerun."
    fi
    if [[ -f "$AGENT_PLIST" ]] && ! cp -p "$AGENT_PLIST" "$work/agent.plist"; then
        rm -rf "$work"
        reload_agent
        app_die "Could not back up $AGENT_PLIST; nothing was changed (its login agent was reloaded)."
    fi
    if [[ -e "$APP" ]]; then
        if ! mv "$APP" "$work/previous.app"; then
            rm -rf "$work"
            reload_agent
            app_die "Could not move $APP aside; nothing was changed (its login agent was reloaded)."
        fi
        had_app=1
    fi
    mv "$work/LocalFlow.app" "$APP" || restore_previous_app "$work"
    # An owned LocalFlow Preview.app (the former separate GPUI download) is
    # superseded by this app. It runs lf-desktop too and holds the same window
    # lock, so it must exit before the new app's login start (which would
    # find the lock taken and exit); it moves to the backup only once the new
    # app runs, so a failed swap leaves it in place.
    if [[ -d "$PREVIEW_APP" && ! -L "$PREVIEW_APP" \
        && "$(plist_value "$PREVIEW_APP/Contents/Info.plist" CFBundleIdentifier)" == "$PREVIEW_ID" ]]; then
        preview_owned=1
        if [[ -n "$stop_helper" ]]; then
            bash "$stop_helper" stop-app "$PREVIEW_APP" >/dev/null 2>&1 || true
        fi
    fi
    restart_app_agent "$helper" "$app_exe" || restore_previous_app "$work"
    if [[ "$preview_owned" == 1 ]] && mv "$PREVIEW_APP" "$work/preview.app"; then
        echo "Moved LocalFlow Preview.app to $APP_BACKUP (LocalFlow.app replaces it)."
    fi
    if [[ "$had_app" == 1 ]]; then
        publish_app_backup "$work"
        echo "The previous app and login agent are in $APP_BACKUP; undo with: $(rollback_command)"
    elif [[ -e "$work/preview.app" ]]; then
        mkdir -p "$APP_BACKUP"
        rm -rf "$APP_BACKUP/LocalFlow Preview.app"
        mv "$work/preview.app" "$APP_BACKUP/LocalFlow Preview.app"
    fi
    rm -rf "$work"
    echo "Installed $APP ($app_exe)."
    echo "$PERMISSIONS_NOTE"
}

# A failed rollback (staging directory $1) whose restored app could not be put
# back into the backup ($2): keep everything where it is and say how to undo
# it by hand, never deleting either app.
rollback_stuck() {
    local work="$1" saved="$2"
    echo "Could not roll back: the login agent of the restored app did not start, and that app could not be put back in $saved." >&2
    echo "The restored app is at: $APP" >&2
    if [[ -e "$work/previous.app" ]]; then
        echo "The app from before the rollback is at: $work/previous.app" >&2
        echo "Undo with: mv \"$APP\" \"$saved\" && mv \"$work/previous.app\" \"$APP\"" >&2
    fi
    if [[ -f "$work/agent.plist" ]]; then
        echo "Its login agent is at: $work/agent.plist" >&2
        echo "Restore it with: cp \"$work/agent.plist\" \"$AGENT_PLIST\"" >&2
    fi
    exit 1
}

# --rollback on macOS: swap the live app with the backup; the live app becomes
# the new backup, so a second --rollback undoes the first. Works offline.
rollback_mac_app() {
    local saved="$APP_BACKUP/LocalFlow.app" work helper exe had_app=0
    if [[ ! -d "$saved" || -L "$saved" ]]; then
        echo "No previous LocalFlow app to roll back to ($saved does not exist); nothing was changed." >&2
        echo "To reinstall instead: bash install.sh." >&2
        exit 1
    fi
    if [[ "$(plist_value "$saved/Contents/Info.plist" CFBundleIdentifier)" != "$APP_ID" ]]; then
        app_die "Refusing to roll back: $saved is not a LocalFlow app ($APP_ID). Nothing was changed."
    fi
    refuse_foreign_app
    helper="$(newest_helper)" || app_die "No LocalFlow login-agent helper found for the rollback; nothing was changed. Run --rollback with the install.sh of a LocalFlow release source or checkout (it carries scripts/macos_launchagent.sh)."
    mkdir -p "$APP_DIR"
    work="$(mktemp -d "$APP_DIR/.localflow-app-install.XXXXXX")"
    cp "$helper" "$work/macos_launchagent.sh"
    helper="$work/macos_launchagent.sh"
    if [[ -f "$APP_BACKUP/$AGENT_LABEL.plist" ]]; then
        cp -p "$APP_BACKUP/$AGENT_LABEL.plist" "$work/saved-agent.plist"
    fi
    if [[ -e "$APP" ]] && ! bash "$helper" stop-app "$APP"; then
        rm -rf "$work"
        reload_agent
        app_die "Could not stop the running LocalFlow app; nothing was changed (its login agent was reloaded). Quit LocalFlow and rerun."
    fi
    if [[ -f "$AGENT_PLIST" ]] && ! cp -p "$AGENT_PLIST" "$work/agent.plist"; then
        rm -rf "$work"
        reload_agent
        app_die "Could not back up $AGENT_PLIST; nothing was changed (its login agent was reloaded)."
    fi
    if [[ -e "$APP" ]]; then
        if ! mv "$APP" "$work/previous.app"; then
            rm -rf "$work"
            reload_agent
            app_die "Could not move $APP aside; nothing was changed (its login agent was reloaded)."
        fi
        had_app=1
    fi
    mv "$saved" "$APP" || restore_previous_app "$work"
    exe="$(plist_value "$APP/Contents/Info.plist" CFBundleExecutable)"
    case "$exe" in
        lf-hub|lf-desktop)
            if ! restart_app_agent "$helper" "$exe"; then
                if ! mv "$APP" "$saved"; then
                    rollback_stuck "$work" "$saved"
                fi
                restore_previous_app "$work"
            fi
            if [[ ! -f "$work/saved-agent.plist" ]]; then
                bash "$helper" disable-autostart >/dev/null
            fi
            ;;
        *)
            restore_agent_file "$work/saved-agent.plist" || true
            ;;
    esac
    rm -f "$work/saved-agent.plist"
    if [[ -e "$APP_BACKUP/LocalFlow Preview.app" ]] \
        && ! mv "$APP_BACKUP/LocalFlow Preview.app" "$work/preview.app"; then
        echo "Rolled back $APP, but $APP_BACKUP could not be updated; the app it replaced is in $work." >&2
        exit 1
    fi
    if [[ "$had_app" == 1 || -e "$work/preview.app" ]]; then
        publish_app_backup "$work"
    else
        rm -rf "$APP_BACKUP"
    fi
    rm -rf "$work"
    echo "Rolled back $APP to the previous app (${exe:-unknown executable}); run --rollback again to undo."
    echo "$PERMISSIONS_NOTE"
}

# --- Linux ownership helpers ---------------------------------------------------
# 0: absent, 1: installed by LocalFlow; 2: foreign (refused).
linux_owned_dest() {
    local path="${1:-$LINUX_DEST}"
    [[ -e "$path" || -L "$path" ]] || return 0
    [[ -d "$path" && ! -L "$path" ]] || return 2
    [[ -f "$path/MANIFEST.json" && ! -L "$path/MANIFEST.json" ]] \
        && grep -qx "  \"name\": \"$LINUX_ROOT\"," "$path/MANIFEST.json" && return 1
    return 2
}

linux_owned_link() {
    local link="$1" target="$2"
    [[ -e "$link" || -L "$link" ]] || return 0
    [[ -L "$link" && "$(readlink "$link")" == "$target" ]] && return 1
    return 2
}

linux_owned_desktop() {
    local entry="$1"
    [[ -e "$entry" || -L "$entry" ]] || return 0
    [[ -f "$entry" && ! -L "$entry" ]] \
        && grep -Eq "^($LINUX_DESKTOP_MARKER|X-LocalFlow-Preview=true)$" "$entry" && return 1
    return 2
}

linux_state() { local s=0; "$@" || s=$?; echo "$s"; }

refuse_foreign_linux() {
    [[ "$(linux_state linux_owned_dest "$LINUX_DEST")" != 2 ]] \
        || app_die "Refusing to replace $LINUX_DEST: it is not a LocalFlow install. Nothing was changed; move it away and rerun."
    local pair name target link
    for pair in "localflow-preview:lf-desktop" "lf-desktop:lf-desktop" "lf:lf" "localflow-mcp:localflow-mcp"; do
        name="${pair%%:*}"
        target="$LINUX_DEST/bin/${pair#*:}"
        link="$LINUX_BIN_DIR/$name"
        [[ "$(linux_state linux_owned_link "$link" "$target")" != 2 ]] \
            || app_die "Refusing to replace $link: it is not a LocalFlow symlink. Nothing was changed; move it away and rerun."
    done
    [[ "$(linux_state linux_owned_desktop "$LINUX_DESKTOP")" != 2 ]] \
        || app_die "Refusing to replace $LINUX_DESKTOP: it was not written by this installer. Nothing was changed; move it away and rerun."
}

linux_desktop_exec_arg() {
    local value="$1"
    value="${value//\\/\\\\}"
    value="${value//\"/\\\"}"
    value="${value//\`/\\\`}"
    value="${value//\$/\\\$}"
    value="\"$value\""
    value="${value//\\/\\\\}"
    printf '%s' "${value//%/%%}"
}

link_linux_bins_and_desktop() {
    mkdir -p "$LINUX_BIN_DIR" "$LINUX_APPS_DIR"
    ln -sfn "$LINUX_DEST/bin/lf-desktop" "$LINUX_BIN_DIR/localflow-preview"
    ln -sfn "$LINUX_DEST/bin/lf-desktop" "$LINUX_BIN_DIR/lf-desktop"
    if [[ -x "$LINUX_DEST/bin/lf" ]]; then
        ln -sfn "$LINUX_DEST/bin/lf" "$LINUX_BIN_DIR/lf"
    fi
    if [[ -x "$LINUX_DEST/bin/localflow-mcp" ]]; then
        ln -sfn "$LINUX_DEST/bin/localflow-mcp" "$LINUX_BIN_DIR/localflow-mcp"
    fi
    {
        printf '[Desktop Entry]\nType=Application\nName=LocalFlow\n'
        printf 'Comment=LocalFlow native desktop app\n'
        printf 'Exec=%s\n' "$(linux_desktop_exec_arg "$LINUX_DEST/bin/lf-desktop")"
        if [[ -f "$LINUX_DEST/share/icons/localflow-preview.png" ]]; then
            printf 'Icon=%s\n' "$(printf '%s' "$LINUX_DEST/share/icons/localflow-preview.png" | sed 's/\\/\\\\/g')"
        fi
        printf 'Terminal=false\nCategories=Utility;Accessibility;\n%s\n' "$LINUX_DESKTOP_MARKER"
    } >"$LINUX_DESKTOP.tmp-$$"
    mv -f "$LINUX_DESKTOP.tmp-$$" "$LINUX_DESKTOP"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$LINUX_APPS_DIR" || true
    fi
}

rollback_linux_app() {
    local saved="$LINUX_BACKUP/$LINUX_ROOT" work had_app=0
    if [[ "$(linux_state linux_owned_dest "$saved")" != 1 ]]; then
        echo "No previous LocalFlow app to roll back to ($saved does not exist); nothing was changed." >&2
        echo "To reinstall instead: bash install.sh." >&2
        exit 1
    fi
    refuse_foreign_linux
    mkdir -p "$LINUX_PARENT"
    work="$(mktemp -d "$LINUX_PARENT/.localflow-linux-rollback.XXXXXX")"
    if [[ -e "$LINUX_DEST" ]]; then
        mv "$LINUX_DEST" "$work/previous" || { rm -rf "$work"; app_die "Could not move $LINUX_DEST aside; nothing was changed."; }
        had_app=1
    fi
    if ! mv "$saved" "$LINUX_DEST"; then
        if [[ "$had_app" == 1 ]]; then mv "$work/previous" "$LINUX_DEST" 2>/dev/null || true; fi
        rm -rf "$work"
        app_die "Could not restore $saved; the previous install was kept."
    fi
    link_linux_bins_and_desktop
    if [[ "$had_app" == 1 ]]; then
        mkdir -p "$LINUX_BACKUP"
        rm -rf "$saved"
        mv "$work/previous" "$saved"
    else
        rm -rf "$LINUX_BACKUP"
    fi
    rm -rf "$work"
    echo "Rolled back $LINUX_DEST to the previous install; run --rollback again to undo."
}

uninstall_linux_app() {
    refuse_foreign_linux
    local pair name target link removed=0
    for pair in "localflow-preview:lf-desktop" "lf-desktop:lf-desktop" "lf:lf" "localflow-mcp:localflow-mcp"; do
        name="${pair%%:*}"
        target="$LINUX_DEST/bin/${pair#*:}"
        link="$LINUX_BIN_DIR/$name"
        if [[ "$(linux_state linux_owned_link "$link" "$target")" == 1 ]]; then
            rm -f "$link"
            removed=1
        fi
    done
    if [[ "$(linux_state linux_owned_desktop "$LINUX_DESKTOP")" == 1 ]]; then
        rm -f "$LINUX_DESKTOP"
        removed=1
        if command -v update-desktop-database >/dev/null 2>&1; then
            update-desktop-database "$LINUX_APPS_DIR" || true
        fi
    fi
    if [[ "$(linux_state linux_owned_dest "$LINUX_DEST")" == 1 ]]; then
        rm -rf "$LINUX_DEST"
        removed=1
    fi
    if [[ -d "$LINUX_BACKUP" ]]; then
        rm -rf "$LINUX_BACKUP"
        removed=1
    fi
    if [[ "$removed" -eq 1 ]]; then
        echo "Removed LocalFlow desktop app, CLI links and backup; user data in ~/.localflow retained."
    else
        echo "LocalFlow is not installed."
    fi
}

if [[ "$UNINSTALL" == 1 ]]; then
    if [[ "$OS" == Darwin ]]; then
        refuse_foreign_app
        rm -f "$HOME/Library/LaunchAgents/com.cortexrnd.localflow.plist"
        uninstall_helper="$(newest_helper)" || uninstall_helper=""
        if [[ -d "$APP" && -n "$uninstall_helper" ]]; then
            bash "$uninstall_helper" stop-app "$APP" \
                || echo "Warning: could not stop the running LocalFlow app; quit it if it is still open." >&2
        fi
        rm -rf "$HOME/Applications/LocalFlow.app"
        if [[ -d "$HOME/Applications/LocalFlow Setup.app" && ! -L "$HOME/Applications/LocalFlow Setup.app" ]]; then
            rm -rf "$HOME/Applications/LocalFlow Setup.app"
        fi
        if [[ -d "$PREVIEW_APP" && ! -L "$PREVIEW_APP" \
            && "$(plist_value "$PREVIEW_APP/Contents/Info.plist" CFBundleIdentifier)" == "$PREVIEW_ID" ]]; then
            if [[ -n "${uninstall_helper:-}" ]]; then
                bash "$uninstall_helper" stop-app "$PREVIEW_APP" >/dev/null 2>&1 || true
            fi
            rm -rf "$PREVIEW_APP"
        fi
        rm -rf "$APP_BACKUP"
        echo "Removed LocalFlow app bundles, the app backup and autostart; settings and models retained."
        if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
            launchctl bootout "gui/$(id -u)/com.cortexrnd.localflow" >/dev/null 2>&1 || true
        fi
        exit 0
    elif [[ "$OS" == Linux ]]; then
        uninstall_linux_app
        exit 0
    else
        echo "--uninstall supports macOS and Linux only." >&2
        exit 1
    fi
fi

if [[ "$ROLLBACK" == 1 ]]; then
    if [[ "$OS" == Darwin ]]; then
        rollback_mac_app
        exit 0
    elif [[ "$OS" == Linux ]]; then
        rollback_linux_app
        exit 0
    else
        echo "--rollback supports macOS and Linux only." >&2
        exit 1
    fi
fi

if [[ "$OS" == Darwin ]]; then
    # Refuse a foreign ~/Applications/LocalFlow.app before downloading anything.
    refuse_foreign_app
    require_default_app_macos
elif [[ "$OS" == Linux ]]; then
    [[ "$(uname -m)" == x86_64 ]] \
        || app_die "Prebuilt Linux packages exist for x86_64 only; this machine reports $(uname -m)."
    refuse_foreign_linux
else
    echo "LocalFlow's installer supports macOS and Linux." >&2
    exit 1
fi

install_linux_system_deps() {
    local -a wayland_packages=()
    local -a packages=()
    if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
        wayland_packages=(wtype)
    fi

    if command -v apt-get >/dev/null 2>&1; then
        local alsa_pkg=libasound2
        echo "Running: sudo apt-get update"
        sudo apt-get update
        if apt-cache show libasound2t64 >/dev/null 2>&1; then
            alsa_pkg=libasound2t64
        fi
        packages=("$alsa_pkg" libxcb1 libxkbcommon0 libxkbcommon-x11-0 libfontconfig1
            ffmpeg xdotool libnotify-bin pulseaudio-utils desktop-file-utils "${wayland_packages[@]}")
        printf 'Running: sudo apt-get install -y %s\n' "${packages[*]}"
        sudo apt-get install -y "${packages[@]}"
    elif command -v dnf >/dev/null 2>&1; then
        packages=(alsa-lib libxcb libxkbcommon libxkbcommon-x11 fontconfig
            ffmpeg-free xdotool libnotify pulseaudio-utils desktop-file-utils "${wayland_packages[@]}")
        printf 'Running: sudo dnf install -y %s\n' "${packages[*]}"
        sudo dnf install -y "${packages[@]}"
    elif command -v pacman >/dev/null 2>&1; then
        packages=(alsa-lib libxcb libxkbcommon libxkbcommon-x11 fontconfig
            ffmpeg xdotool libnotify libpulse desktop-file-utils "${wayland_packages[@]}")
        printf 'Running: sudo pacman --needed --noconfirm -S %s\n' "${packages[*]}"
        sudo pacman --needed --noconfirm -S "${packages[@]}"
    elif command -v zypper >/dev/null 2>&1; then
        packages=(libasound2 libxcb1 libxkbcommon0 libxkbcommon-x11-0 fontconfig
            ffmpeg xdotool libnotify-tools pulseaudio-utils desktop-file-utils "${wayland_packages[@]}")
        printf 'Running: sudo zypper install -y %s\n' "${packages[*]}"
        sudo zypper install -y "${packages[@]}"
    else
        echo "Unknown package manager. Install ALSA, libxcb, libxkbcommon, libxkbcommon-x11,"
        echo "fontconfig, Vulkan drivers, ffmpeg, xdotool, libnotify, and PulseAudio utilities."
        if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
            echo "Wayland detected; also install wtype."
        fi
    fi
}

# True when the Xcode Command Line Tools are installed. /usr/bin/git is a shim
# that pops up an install dialog without them.
mac_has_clt() {
    xcode-select -p >/dev/null 2>&1
}

mac_exec_allowed() {
    if [[ "$1" == /usr/bin/* ]] && ! mac_has_clt; then
        return 1
    fi
    return 0
}

find_git() {
    local resolved
    resolved="$(command -v git 2>/dev/null)" || return 1
    if [[ "$OS" == "Darwin" ]] && ! mac_exec_allowed "$resolved"; then
        return 1
    fi
    return 0
}

# Print the lowercase SHA-256 of file $1 (sha256sum, or shasum on macOS).
sha256_of() {
    local digest
    if command -v sha256sum >/dev/null 2>&1; then
        read -r digest _ < <(sha256sum "$1") || return 1
    elif command -v shasum >/dev/null 2>&1; then
        read -r digest _ < <(shasum -a 256 "$1") || return 1
    else
        echo "Neither sha256sum nor shasum is available to verify the download." >&2
        return 1
    fi
    printf '%s\n' "$digest" | tr '[:upper:]' '[:lower:]'
}

# Succeed only when file $1 matches the SHA-256 listed for name $3 in the
# sha256sum-format checksum file $2.
verify_sha256() {
    local file="$1" sums="$2" name="$3" hash entry expected="" actual
    while read -r hash entry || [[ -n "$hash" ]]; do
        entry="${entry%$'\r'}"
        entry="${entry#\*}"
        if [[ "$entry" == "$name" ]]; then
            expected="$(printf '%s\n' "$hash" | tr '[:upper:]' '[:lower:]')"
            break
        fi
    done <"$sums"
    if [[ ! "$expected" =~ ^[0-9a-f]{64}$ ]]; then
        echo "SHA256SUMS has no valid entry for $name." >&2
        return 1
    fi
    actual="$(sha256_of "$file")" || return 1
    if [[ "$actual" != "$expected" ]]; then
        echo "SHA-256 mismatch for $name: expected $expected, got $actual." >&2
        return 1
    fi
    echo "Verified SHA-256 of $name."
}

# Succeed when file $1 contains a line matching regex $2 (read without pipe so
# set -euo pipefail never sees SIGPIPE).
file_has_line() {
    local file="$1" pattern="$2" line
    [[ -f "$file" ]] || return 1
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%$'\r'}"
        if [[ "$line" =~ $pattern ]]; then
            return 0
        fi
    done <"$file"
    return 1
}

# Succeed when directory $1 holds a LocalFlow Rust workspace + GPUI desktop app.
is_localflow_source_tree() {
    file_has_line "$1/rust/Cargo.toml" '^[[:space:]]*\[workspace\.package\][[:space:]]*(#.*)?$' \
        && file_has_line "$1/rust/lf-desktop/Cargo.toml" '^[[:space:]]*name[[:space:]]*=[[:space:]]*"lf-desktop"[[:space:]]*(#.*)?$'
}

# Succeed when directory $1 is a git checkout of LocalFlow. Only such a
# checkout may be replaced by the verified release archive.
is_localflow_checkout() {
    [[ -e "$1/.git" ]] && is_localflow_source_tree "$1"
}

# Print an unused path next to directory $1 for preserving a replaced git
# checkout: <name>.git-backup-<timestamp>-<pid>[-<n>].
git_backup_path() {
    local trimmed="$1" parent base stamp candidate n=1
    while [[ "$trimmed" == */ && "$trimmed" != / ]]; do trimmed="${trimmed%/}"; done
    parent="$(dirname "$trimmed")"
    base="${trimmed##*/}"
    stamp="$(date +%Y%m%d-%H%M%S 2>/dev/null)" || stamp=""
    candidate="$parent/$base.git-backup-${stamp:+$stamp-}$$"
    while [[ -e "$candidate" || -L "$candidate" ]]; do
        n=$((n + 1))
        candidate="$parent/$base.git-backup-${stamp:+$stamp-}$$-$n"
    done
    printf '%s\n' "$candidate"
}

# Exit with an explanation, removing staging directory $1 if given, when $REPO
# has a .git FILE (linked worktree or submodule).
refuse_linked_git_replacement() {
    [[ -f "$REPO/.git" ]] || return 0
    if [[ -n "${1:-}" ]]; then rm -rf "$1"; fi
    echo "Refusing to replace $REPO: its .git is a file, so it is a linked git worktree or submodule." >&2
    echo "Moving it would break its repository's worktree/submodule bookkeeping; $REPO was left unchanged." >&2
    echo "Save your work, then remove it with git (git worktree remove, or git submodule deinit), or set LOCALFLOW_HOME to another directory." >&2
    exit 1
}

# Replace $REPO with the fully prepared source in $1/src (staging directory $1,
# a sibling of $REPO), then remove $1. A replaced checkout with a .git directory
# is moved intact to a sibling backup whose path is printed.
publish_staged_source() {
    local tmp="$1" previous backup=""
    refuse_linked_git_replacement "$tmp"
    if [[ -e "$REPO" ]]; then
        previous="$tmp/previous"
        if [[ -e "$REPO/.git" || -L "$REPO/.git" ]]; then
            backup="$(git_backup_path "$REPO")"
            previous="$backup"
            echo "Backing up the existing git checkout at $REPO to $backup."
        fi
        if ! mv "$REPO" "$previous"; then
            rm -rf "$tmp"
            echo "Could not move $REPO aside${backup:+ to $backup}; $REPO was left unchanged." >&2
            exit 1
        fi
        if ! mv "$tmp/src" "$REPO"; then
            if ! mv "$previous" "$REPO"; then
                echo "Could not replace $REPO or restore it; the previous install is at $previous" >&2
                exit 1
            fi
            rm -rf "$tmp"
            echo "Could not replace $REPO; the previous install was restored." >&2
            exit 1
        fi
        if [[ -n "$backup" ]]; then
            echo "Previous git checkout preserved at: $backup"
        fi
    else
        mv "$tmp/src" "$REPO"
    fi
    rm -rf "$tmp"
}

# Download the source tarball into $REPO. Without LOCALFLOW_REF this is the
# pinned release asset verified against SHA256SUMS; a custom LOCALFLOW_REF uses
# GitHub's unverified codeload.
install_tarball() {
    local parent tmp url asset="" names verbose member line odd
    parent="$(dirname "$REPO")"
    mkdir -p "$parent"
    tmp="$(mktemp -d "$parent/.localflow-download.XXXXXX")"
    if [[ -n "${LOCALFLOW_REF:-}" ]]; then
        url="https://codeload.github.com/CortexRND/localflow/tar.gz/$LOCALFLOW_REF"
        echo "Downloading LocalFlow source ($LOCALFLOW_REF, not checksum-verified)..."
    else
        asset="localflow-$LOCALFLOW_VERSION.tar.gz"
        url="$RELEASE_BASE_URL/$asset"
        echo "Downloading LocalFlow $LOCALFLOW_RELEASE..."
    fi
    mkdir "$tmp/src"
    if ! curl -fsSL "$url" -o "$tmp/source.tar.gz"; then
        rm -rf "$tmp"
        echo "Could not download LocalFlow from $url" >&2
        exit 1
    fi
    if [[ -n "$asset" ]]; then
        if ! curl -fsSL "$RELEASE_BASE_URL/SHA256SUMS" -o "$tmp/SHA256SUMS"; then
            rm -rf "$tmp"
            echo "Could not download LocalFlow from $RELEASE_BASE_URL/SHA256SUMS" >&2
            exit 1
        fi
        if ! verify_sha256 "$tmp/source.tar.gz" "$tmp/SHA256SUMS" "$asset"; then
            rm -rf "$tmp"
            echo "Refusing to install: $url failed checksum verification; the download was removed." >&2
            exit 1
        fi
    fi
    names="$(tar -tzf "$tmp/source.tar.gz")" || { rm -rf "$tmp"; echo "Could not download LocalFlow from $url" >&2; exit 1; }
    verbose="$(tar -tvzf "$tmp/source.tar.gz")" || { rm -rf "$tmp"; echo "Could not download LocalFlow from $url" >&2; exit 1; }
    if [[ -z "$names" || "$(printf '%s\n' "$names" | wc -l)" -ne "$(printf '%s\n' "$verbose" | wc -l)" ]]; then
        rm -rf "$tmp"
        echo "Refusing to install: source archive from $url has invalid members." >&2
        exit 1
    fi
    while IFS= read -r member; do
        member="${member%/}"
        if [[ "$member" == /* || "/$member/" == */../* || "/$member/" == */./* || "$member" == *//* || "$member" =~ [[:cntrl:]] || "$member" == *\\* ]]; then
            rm -rf "$tmp"
            echo "Refusing to install: source archive from $url has an unsafe member path: $member" >&2
            exit 1
        fi
    done <<<"$names"
    while IFS= read -r line; do
        case "${line:0:1}" in
            -|d|g|x) ;;
            *)
                rm -rf "$tmp"
                echo "Refusing to install: source archive from $url contains a non-regular entry: $line" >&2
                exit 1
                ;;
        esac
    done <<<"$verbose"
    if ! tar -xzf "$tmp/source.tar.gz" -C "$tmp/src" --strip-components=1 --no-same-owner \
        || ! is_localflow_source_tree "$tmp/src"; then
        rm -rf "$tmp"
        echo "Could not download LocalFlow from $url" >&2
        exit 1
    fi
    odd="$(find "$tmp/src" \( ! -type f ! -type d \) -print -o \( -type f -links +1 \) -print)"
    if [[ -n "$odd" ]]; then
        rm -rf "$tmp"
        echo "Refusing to install: source archive from $url unpacked links or special files." >&2
        exit 1
    fi
    : >"$tmp/src/.localflow-tarball"
    publish_staged_source "$tmp"
}

# Replace an archive install at $REPO with a git checkout of LOCALFLOW_REF.
install_git_ref() {
    local parent tmp url="${LOCALFLOW_REPO_URL:-https://github.com/CortexRND/localflow.git}"
    parent="$(dirname "$REPO")"
    mkdir -p "$parent"
    tmp="$(mktemp -d "$parent/.localflow-download.XXXXXX")"
    echo "Cloning LocalFlow from $url to check out $LOCALFLOW_REF (not checksum-verified)..."
    if ! git clone "$url" "$tmp/src"; then
        rm -rf "$tmp"
        echo "Could not clone $url; $REPO was left unchanged." >&2
        exit 1
    fi
    local status=0
    fetch_and_checkout_ref "$tmp/src" || status=$?
    if [[ "$status" == 1 ]]; then
        rm -rf "$tmp"
        echo "Could not fetch $LOCALFLOW_REF from $url; $REPO was left unchanged." >&2
        exit 1
    fi
    if [[ "$status" != 0 ]] || ! is_localflow_source_tree "$tmp/src"; then
        rm -rf "$tmp"
        echo "Could not check out $LOCALFLOW_REF from $url; $REPO was left unchanged." >&2
        exit 1
    fi
    publish_staged_source "$tmp"
    GIT_REF_INSTALLED=1
}

fetch_and_checkout_ref() {
    local ref="$LOCALFLOW_REF"
    case "$ref" in
        refs/remotes/origin/?*) ref="${ref#refs/remotes/origin/}" ;;
        origin/?*) ref="${ref#origin/}" ;;
    esac
    git -C "$1" fetch origin "$ref" || return 1
    git -C "$1" checkout --detach FETCH_HEAD || return 2
}

wait_for_ollama() {
    local attempt
    for ((attempt = 1; attempt <= 30; attempt++)); do
        if curl --silent --fail http://127.0.0.1:11434/api/tags >/dev/null; then
            return 0
        fi
        sleep 1
    done
    echo "Warning: Ollama did not respond within 30 seconds; LocalFlow setup will show it as unavailable." >&2
    return 1
}

# Install (when missing) and start Ollama, then pull $OLLAMA_MODEL unless it
# is already there. Never fatal: every failure warns and returns non-zero so
# the LocalFlow install carries on (offline, no Homebrew, no sudo, ...).
OLLAMA_SKIP_HINT="LocalFlow works without it; install Ollama later from https://ollama.com/download and run: ollama pull $OLLAMA_MODEL"
provision_ollama() {
    if ! command -v ollama >/dev/null 2>&1; then
        if [[ "$OS" == "Darwin" ]]; then
            if ! command -v brew >/dev/null 2>&1; then
                echo "Warning: installing Ollama requires Homebrew; skipping Ollama. $OLLAMA_SKIP_HINT" >&2
                return 1
            fi
            if ! brew install ollama; then
                echo "Warning: could not install Ollama with Homebrew; skipping Ollama. $OLLAMA_SKIP_HINT" >&2
                return 1
            fi
        else
            local ollama_installer
            ollama_installer="$(curl -fsSL https://ollama.com/install.sh)" || ollama_installer=""
            if [[ -z "$ollama_installer" ]] || ! printf '%s\n' "$ollama_installer" | sh; then
                echo "Warning: could not install Ollama (offline or no permission); skipping Ollama. $OLLAMA_SKIP_HINT" >&2
                return 1
            fi
        fi
        if ! command -v ollama >/dev/null 2>&1; then
            echo "Warning: Ollama is not on PATH after installing it; skipping Ollama. $OLLAMA_SKIP_HINT" >&2
            return 1
        fi
    fi
    if ! pgrep -x ollama >/dev/null 2>&1; then
        local ollama_log
        if [[ "$OS" == "Darwin" ]]; then
            ollama_log="$HOME/Library/Logs/localflow-ollama.log"
        else
            ollama_log="$HOME/.local/state/localflow/ollama.log"
        fi
        mkdir -p "$(dirname "$ollama_log")" || true
        nohup ollama serve >"$ollama_log" 2>&1 </dev/null &
    fi
    wait_for_ollama || return 1
    # grep reads everything (no -q), so pipefail never sees an early SIGPIPE.
    if ollama list 2>/dev/null | awk 'NR > 1 { print $1 }' | grep -Fx -- "$OLLAMA_MODEL" >/dev/null; then
        echo "Ollama model $OLLAMA_MODEL is already installed."
        return 0
    fi
    echo "Pulling the Ollama cleanup model $OLLAMA_MODEL..."
    if ! ollama pull "$OLLAMA_MODEL"; then
        echo "Warning: could not pull $OLLAMA_MODEL (offline?); LocalFlow setup can download a cleanup model later, or run: ollama pull $OLLAMA_MODEL" >&2
        return 1
    fi
}

# The release's app archive architecture for this Mac. A Rosetta shell
# (uname -m prints x86_64 on Apple silicon) still gets the arm64 app.
mac_app_arch() {
    case "$(uname -m)" in
        arm64) echo arm64 ;;
        x86_64)
            if [[ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" == 1 ]]; then
                echo arm64
            else
                echo x86_64
            fi
            ;;
        *) echo "LocalFlow's app is built for arm64 and x86_64 Macs only; this Mac reports $(uname -m)." >&2; return 1 ;;
    esac
}

# Build the app archive from the source in $REPO (a checkout or LOCALFLOW_REF
# install, never the pinned release) into $1/build.
build_app_archive() {
    local out="$1/build" missing=""
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
    command -v cargo >/dev/null 2>&1 || missing="$missing cargo"
    command -v cmake >/dev/null 2>&1 || missing="$missing cmake"
    if [[ "$OS" == Darwin ]]; then
        xcrun -sdk macosx -f metal >/dev/null 2>&1 || missing="$missing Xcode's Metal compiler (xcrun -sdk macosx -f metal)"
    fi
    if [[ -n "$missing" ]]; then
        if [[ "$OS" == Darwin ]]; then
            echo "Building LocalFlow's app from the source in $REPO needs full Xcode (not only the Command Line Tools), Rust and CMake; missing:$missing." >&2
            echo "Install Xcode and rerun, or set LOCALFLOW_APP_ARCHIVE to an absolute LocalFlow-<ver>-macos-<arch>.tar.gz with its .sha256 beside it." >&2
        else
            echo "Building LocalFlow's app from the source in $REPO needs Rust and CMake; missing:$missing." >&2
            echo "Install them and rerun, or set LOCALFLOW_APP_ARCHIVE to an absolute LocalFlow-Preview-<ver>-linux-x86_64.tar.gz with its .sha256 beside it." >&2
        fi
        return 1
    fi
    echo "Building LocalFlow's app from $REPO (this takes a while)..."
    bash "$REPO/scripts/build_gpui_package.sh" "$out" || return 1
}

# Fetch and checksum the macOS app archive into staging directory $1; print
# the verified archive path and its name.
fetch_mac_app_archive() {
    local work="$1" arch name url archive sums found
    if [[ -n "${LOCALFLOW_APP_ARCHIVE:-}" ]]; then
        archive="$LOCALFLOW_APP_ARCHIVE"
        name="${archive##*/}"
        [[ "$archive" == /* && -f "$archive" ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE must be the absolute path of an app archive: $archive" >&2; return 1; }
        [[ "$name" =~ ^LocalFlow-[0-9]+\.[0-9]+\.[0-9]+-macos-(arm64|x86_64)\.tar\.gz$ ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE is not named LocalFlow-<ver>-macos-<arch>.tar.gz: $name" >&2; return 1; }
        arch="$(mac_app_arch)" || return 1
        found="${name%.tar.gz}"
        found="${found##*-macos-}"
        [[ "$found" == "$arch" ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE is built for $found, but this Mac needs the $arch app: $name" >&2; return 1; }
        [[ -f "$archive.sha256" ]] \
            || { echo "Refusing to install $archive: its checksum file $archive.sha256 is missing." >&2; return 1; }
        echo "Installing the LocalFlow app from $archive (a local build: checked against its .sha256, not release-verified)." >&2
        cp "$archive" "$work/$name" || return 1
        verify_sha256 "$work/$name" "$archive.sha256" "$name" >&2 \
            || { echo "Refusing to install: $archive failed checksum verification." >&2; return 1; }
    elif [[ "$FROM_CHECKOUT" -eq 1 || -n "${LOCALFLOW_REF:-}" ]]; then
        build_app_archive "$work" >&2 || return 1
        found=""
        for archive in "$work/build"/LocalFlow-*-macos-*.tar.gz; do
            [[ -f "$archive" ]] || continue
            [[ -z "$found" ]] || { echo "The app build produced more than one archive." >&2; return 1; }
            found="$archive"
        done
        [[ -n "$found" ]] || { echo "The app build produced no LocalFlow-<ver>-macos-<arch>.tar.gz." >&2; return 1; }
        name="${found##*/}"
        mv "$found" "$work/$name" || return 1
        verify_sha256 "$work/$name" "$found.sha256" "$name" >&2 \
            || { echo "Refusing to install: the built $name does not match its checksum." >&2; return 1; }
    else
        arch="$(mac_app_arch)" || return 1
        name="LocalFlow-$LOCALFLOW_VERSION-macos-$arch.tar.gz"
        sums="$work/SHA256SUMS"
        echo "Downloading the LocalFlow app $LOCALFLOW_RELEASE for $arch..." >&2
        if ! curl -fsSL "$RELEASE_BASE_URL/SHA256SUMS" -o "$sums"; then
            echo "Could not download $RELEASE_BASE_URL/SHA256SUMS; the existing install was left unchanged." >&2
            return 1
        fi
        url="$RELEASE_BASE_URL/$name"
        if ! curl -fsSL "$url" -o "$work/$name"; then
            echo "Could not download $url; the existing install was left unchanged." >&2
            return 1
        fi
        if ! verify_sha256 "$work/$name" "$sums" "$name" >&2; then
            echo "Refusing to install: $url failed checksum verification; the existing install was left unchanged." >&2
            return 1
        fi
    fi
    printf '%s\n%s\n' "$work/$name" "$name"
}

# Fetch and checksum the Linux GPUI archive into staging directory $1; print
# the verified archive path and its name.
fetch_linux_app_archive() {
    local work="$1" name url archive sums found
    if [[ -n "${LOCALFLOW_APP_ARCHIVE:-}" ]]; then
        archive="$LOCALFLOW_APP_ARCHIVE"
        name="${archive##*/}"
        [[ "$archive" == /* && -f "$archive" ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE must be the absolute path of an app archive: $archive" >&2; return 1; }
        [[ "$name" =~ ^LocalFlow-Preview-[0-9]+\.[0-9]+\.[0-9]+-linux-x86_64\.tar\.gz$ ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE is not named LocalFlow-Preview-<ver>-linux-x86_64.tar.gz: $name" >&2; return 1; }
        [[ -f "$archive.sha256" ]] \
            || { echo "Refusing to install $archive: its checksum file $archive.sha256 is missing." >&2; return 1; }
        echo "Installing LocalFlow from $archive (a local build: checked against its .sha256, not release-verified)." >&2
        cp "$archive" "$work/$name" || return 1
        verify_sha256 "$work/$name" "$archive.sha256" "$name" >&2 \
            || { echo "Refusing to install: $archive failed checksum verification." >&2; return 1; }
    elif [[ "$FROM_CHECKOUT" -eq 1 || -n "${LOCALFLOW_REF:-}" ]]; then
        build_app_archive "$work" >&2 || return 1
        found=""
        for archive in "$work/build"/LocalFlow-Preview-*-linux-x86_64.tar.gz; do
            [[ -f "$archive" ]] || continue
            [[ -z "$found" ]] || { echo "The app build produced more than one archive." >&2; return 1; }
            found="$archive"
        done
        [[ -n "$found" ]] || { echo "The app build produced no LocalFlow-Preview-<ver>-linux-x86_64.tar.gz." >&2; return 1; }
        name="${found##*/}"
        mv "$found" "$work/$name" || return 1
        verify_sha256 "$work/$name" "$found.sha256" "$name" >&2 \
            || { echo "Refusing to install: the built $name does not match its checksum." >&2; return 1; }
    else
        name="LocalFlow-Preview-$LOCALFLOW_VERSION-linux-x86_64.tar.gz"
        sums="$work/$PREVIEW_SUMS_NAME"
        echo "Downloading LocalFlow $LOCALFLOW_RELEASE for linux-x86_64..." >&2
        if ! curl -fsSL "$RELEASE_BASE_URL/$PREVIEW_SUMS_NAME" -o "$sums"; then
            if ! curl -fsSL "$RELEASE_BASE_URL/SHA256SUMS" -o "$sums"; then
                echo "Could not download $RELEASE_BASE_URL/$PREVIEW_SUMS_NAME; the existing install was left unchanged." >&2
                return 1
            fi
        fi
        url="$RELEASE_BASE_URL/$name"
        if ! curl -fsSL "$url" -o "$work/$name"; then
            echo "Could not download $url; the existing install was left unchanged." >&2
            return 1
        fi
        if ! verify_sha256 "$work/$name" "$sums" "$name" >&2; then
            echo "Refusing to install: $url failed checksum verification; the existing install was left unchanged." >&2
            return 1
        fi
    fi
    printf '%s\n%s\n' "$work/$name" "$name"
}

# Unpack a tar.gz archive $2 (name $3) with expected single top-level directory
# $4 into staging directory $1 as $1/$4, rejecting unsafe paths/links/specials.
unpack_safe_archive() {
    local work="$1" archive="$2" name="$3" root="$4" names verbose member line odd
    names="$(tar -tzf "$archive")" || { echo "$name is not a readable gzip tar archive." >&2; return 1; }
    verbose="$(tar -tvzf "$archive")" || { echo "$name is not a readable gzip tar archive." >&2; return 1; }
    [[ -n "$names" ]] || { echo "$name is empty." >&2; return 1; }
    [[ "$(printf '%s\n' "$names" | wc -l)" -eq "$(printf '%s\n' "$verbose" | wc -l)" ]] \
        || { echo "$name has member names spanning lines." >&2; return 1; }
    while IFS= read -r member; do
        member="${member%/}"
        [[ "$member" == "$root" || "$member" == "$root"/* ]] \
            || { echo "$name has an unexpected member: $member" >&2; return 1; }
        [[ "/$member/" != */../* && "/$member/" != */./* && "$member" != *//* ]] \
            || { echo "$name has an unsafe member path: $member" >&2; return 1; }
        [[ ! "$member" =~ [[:cntrl:]] && "$member" != *\\* ]] \
            || { echo "$name has an unsafe member name: $member" >&2; return 1; }
    done <<<"$names"
    while IFS= read -r line; do
        case "${line:0:1}" in
            -|d) ;;
            *) echo "$name has a member that is not a regular file or directory: $line" >&2; return 1 ;;
        esac
    done <<<"$verbose"
    mkdir "$work/unpack"
    tar -xzf "$archive" -C "$work/unpack" --no-same-owner || { echo "Could not unpack $name." >&2; return 1; }
    odd="$(find "$work/unpack" \( ! -type f ! -type d \) -print -o \( -type f -links +1 \) -print)"
    [[ -z "$odd" ]] || { echo "$name unpacked links or special files: $odd" >&2; return 1; }
    [[ "$(ls -A "$work/unpack")" == "$root" ]] || { echo "$name does not unpack to exactly $root." >&2; return 1; }
    mv "$work/unpack/$root" "$work/$root" && rmdir "$work/unpack"
}

# Check the unpacked macOS app $1/LocalFlow.app (archive name $2) before it
# replaces anything.
check_mac_app_bundle() {
    local work="$1" name="$2" new="$1/LocalFlow.app" plist version minimum system reported
    plist="$new/Contents/Info.plist"
    version="${name#LocalFlow-}"
    version="${version%%-macos-*}"
    [[ -f "$plist" ]] || { echo "$name has no Info.plist." >&2; return 1; }
    [[ "$(plist_value "$plist" CFBundleIdentifier)" == "$APP_ID" ]] \
        || { echo "$name is not the LocalFlow app ($APP_ID)." >&2; return 1; }
    [[ "$(plist_value "$plist" CFBundleExecutable)" == lf-desktop ]] \
        || { echo "$name does not run lf-desktop." >&2; return 1; }
    [[ "$(plist_value "$plist" CFBundleShortVersionString)" == "$version" ]] \
        || { echo "$name's bundle version does not match $version." >&2; return 1; }
    [[ "$(plist_value "$plist" LocalFlowRuntime)" == rust ]] \
        || { echo "$name does not carry LocalFlowRuntime=rust." >&2; return 1; }
    [[ -f "$new/Contents/MacOS/lf-desktop" && -x "$new/Contents/MacOS/lf-desktop" ]] \
        || { echo "$name has no executable lf-desktop." >&2; return 1; }
    [[ -f "$new/Contents/Resources/macos_launchagent.sh" && -x "$new/Contents/Resources/macos_launchagent.sh" ]] \
        || { echo "$name has no executable login-agent helper." >&2; return 1; }
    minimum="$(plist_value "$plist" LSMinimumSystemVersion)"
    system="$(sw_vers -productVersion 2>/dev/null || true)"
    if [[ ! "$minimum" =~ ^[0-9]+(\.[0-9]+)*$ || ! "$system" =~ ^[0-9]+(\.[0-9]+)*$ ]]; then
        echo "Could not compare $name's minimum macOS ('$minimum') with this Mac's ('$system')." >&2
        return 1
    fi
    if version_lt "$system" "$minimum"; then
        echo "LocalFlow needs macOS $minimum or later; this Mac runs $system." >&2
        return 1
    fi
    codesign --verify --deep --strict "$new" || { echo "$name's code signature does not verify." >&2; return 1; }
    if ! reported="$(env -i PATH=/usr/bin:/bin HOME="$work" LANG=C "$new/Contents/MacOS/lf-desktop" --version 2>"$work/version.err")"; then
        cat "$work/version.err" >&2
        echo "lf-desktop from $name does not start on this Mac (see above)." >&2
        return 1
    fi
    [[ "$reported" == "lf-desktop $version" ]] \
        || { echo "lf-desktop reports '$reported', expected 'lf-desktop $version'." >&2; return 1; }
    rm -f "$work/version.err"
}

# Check the unpacked Linux package $1/localflow-preview (archive name $2).
check_linux_package() {
    local work="$1" name="$2" new="$1/$LINUX_ROOT" manifest version listed present exe reported
    manifest="$new/MANIFEST.json"
    version="${name#LocalFlow-Preview-}"
    version="${version%%-linux-*}"
    [[ -f "$manifest" ]] || { echo "$name has no MANIFEST.json." >&2; return 1; }
    field() { sed -n "s/^  \"$1\": \"\\([^\"]*\\)\",\$/\\1/p" "$manifest"; }
    [[ "$(field name)" == "$LINUX_ROOT" && "$(field version)" == "$version" \
        && "$(field os)" == linux && "$(field arch)" == x86_64 ]] \
        || { echo "$name's MANIFEST.json does not describe LocalFlow $version for linux-x86_64." >&2; return 1; }
    listed="$(sed -n 's/^    "\([^"]*\)": "\([0-9a-f]\{64\}\)",\{0,1\}$/\1 \2/p' "$manifest" | LC_ALL=C sort)"
    present="$(cd "$new" && find . -type f ! -path ./MANIFEST.json | sed 's|^\./||' | LC_ALL=C sort | while IFS= read -r rel; do
        printf '%s %s\n' "$rel" "$(sha256_of "$rel")"
    done)"
    [[ -n "$listed" && "$listed" == "$present" ]] || { echo "$name's files do not match its MANIFEST.json." >&2; return 1; }
    exe="$new/bin/lf-desktop"
    [[ -f "$exe" && -x "$exe" ]] || { echo "$name has no executable lf-desktop." >&2; return 1; }
    if ! reported="$(env -i PATH=/usr/bin:/bin HOME="$work" LANG=C "$exe" --version 2>"$work/version.err")"; then
        cat "$work/version.err" >&2
        echo "lf-desktop from $name does not start on this machine (see above; check the system libraries in README.txt)." >&2
        return 1
    fi
    [[ "$reported" == "lf-desktop $version" ]] \
        || { echo "lf-desktop reports '$reported', expected 'lf-desktop $version'." >&2; return 1; }
    rm -f "$work/version.err"
}

# Install the native macOS GPUI app. Every check runs on a staged copy; the
# live app and agent change only in swap_in_app.
install_mac_app() {
    local work fetched archive name
    refuse_foreign_app
    mkdir -p "$APP_DIR"
    work="$(mktemp -d "$APP_DIR/.localflow-app-install.XXXXXX")"
    if ! fetched="$(fetch_mac_app_archive "$work")"; then
        rm -rf "$work"
        exit 1
    fi
    archive="$(printf '%s\n' "$fetched" | sed -n 1p)"
    name="$(printf '%s\n' "$fetched" | sed -n 2p)"
    if ! unpack_safe_archive "$work" "$archive" "$name" LocalFlow.app \
        || ! check_mac_app_bundle "$work" "$name"; then
        rm -rf "$work"
        app_die "Refusing to install $name; the existing install was left unchanged."
    fi
    rm -f "$archive"
    swap_in_app "$work" lf-desktop
}

# Install the native Linux GPUI package transactionally with backup for --rollback.
install_linux_app() {
    local work fetched archive name had_app=0
    refuse_foreign_linux
    mkdir -p "$LINUX_PARENT"
    work="$(mktemp -d "$LINUX_PARENT/.localflow-linux-install.XXXXXX")"
    if ! fetched="$(fetch_linux_app_archive "$work")"; then
        rm -rf "$work"
        exit 1
    fi
    archive="$(printf '%s\n' "$fetched" | sed -n 1p)"
    name="$(printf '%s\n' "$fetched" | sed -n 2p)"
    if ! unpack_safe_archive "$work" "$archive" "$name" "$LINUX_ROOT" \
        || ! check_linux_package "$work" "$name"; then
        rm -rf "$work"
        app_die "Refusing to install $name; the existing install was left unchanged."
    fi
    rm -f "$archive"
    if [[ -e "$LINUX_DEST" ]]; then
        mv "$LINUX_DEST" "$work/previous" || { rm -rf "$work"; app_die "Could not move $LINUX_DEST aside; nothing was changed."; }
        had_app=1
    fi
    if ! mv "$work/$LINUX_ROOT" "$LINUX_DEST"; then
        if [[ "$had_app" == 1 ]]; then mv "$work/previous" "$LINUX_DEST" 2>/dev/null || true; fi
        rm -rf "$work"
        app_die "Could not install $LINUX_DEST; the previous install was restored."
    fi
    link_linux_bins_and_desktop
    if [[ "$had_app" == 1 ]]; then
        mkdir -p "$LINUX_BACKUP"
        rm -rf "${LINUX_BACKUP:?}/${LINUX_ROOT:?}"
        mv "$work/previous" "$LINUX_BACKUP/$LINUX_ROOT"
        echo "The previous app is in $LINUX_BACKUP; undo with: $(rollback_command)"
    fi
    rm -rf "$work"
    echo "Installed LocalFlow at $LINUX_DEST"
    case ":${PATH}:" in
        *":$LINUX_BIN_DIR:"*) ;;
        *) echo "Warning: add $LINUX_BIN_DIR to PATH to use lf, lf-desktop and localflow-mcp." >&2 ;;
    esac
}

if [[ "$OS" == Darwin ]]; then
    for brew_dir in /opt/homebrew/bin /usr/local/bin; do
        if [[ -x "$brew_dir/brew" ]]; then export PATH="$PATH:$brew_dir"; fi
    done
elif [[ "$OS" == Linux ]]; then
    if [[ "$NO_SYSTEM_DEPS" -eq 1 ]]; then
        echo "Skipping Linux system dependency installation."
    else
        install_linux_system_deps
    fi
fi

SCRIPT_SOURCE="${BASH_SOURCE[0]:-}"
SCRIPT_DIR=""
FROM_CHECKOUT=0
if [[ -n "$SCRIPT_SOURCE" && -f "$SCRIPT_SOURCE" ]]; then
    SCRIPT_DIR="$(cd -- "$(dirname -- "$SCRIPT_SOURCE")" && pwd)"
fi
if [[ -n "$SCRIPT_DIR" && -e "$SCRIPT_DIR/.git" ]] && is_localflow_source_tree "$SCRIPT_DIR"; then
    REPO="$SCRIPT_DIR"
    FROM_CHECKOUT=1
else
    REPO="${LOCALFLOW_HOME:-$HOME/.localflow/app}"
    if [[ -n "${LOCALFLOW_REF:-}" ]]; then
        if [[ -e "$REPO/.git" ]]; then
            : # Existing git install; checked out at LOCALFLOW_REF below.
        elif [[ -f "$REPO/.localflow-tarball" ]]; then
            if find_git; then
                install_git_ref
            else
                echo "Warning: no usable git found; downloading $LOCALFLOW_REF from codeload.github.com instead (refs such as origin/main need git)." >&2
                install_tarball
            fi
        elif [[ -e "$REPO" ]]; then
            echo "Install destination exists but is not a LocalFlow install: $REPO" >&2
            exit 1
        elif find_git; then
            mkdir -p "$(dirname "$REPO")"
            git clone "${LOCALFLOW_REPO_URL:-https://github.com/CortexRND/localflow.git}" "$REPO"
        else
            echo "No usable git found; downloading a source tarball instead."
            install_tarball
        fi
    elif [[ -f "$REPO/.localflow-tarball" ]]; then
        install_tarball
    elif is_localflow_checkout "$REPO"; then
        refuse_linked_git_replacement
        echo "Existing git checkout at $REPO will be replaced by the $LOCALFLOW_RELEASE release archive once it passes SHA256SUMS verification (the checkout is backed up next to it)."
        install_tarball
    elif [[ -e "$REPO" ]]; then
        echo "Install destination exists but is not a LocalFlow install: $REPO" >&2
        exit 1
    else
        install_tarball
    fi
fi

if [[ "$GIT_REF_INSTALLED" -eq 1 ]]; then
    : # Archive install just replaced by a staged checkout of LOCALFLOW_REF.
elif [[ ! -e "$REPO/.git" ]]; then
    : # Archive install: already at the requested (and, by default, verified) release.
elif [[ -z "${LOCALFLOW_REF:-}" && "$FROM_CHECKOUT" -ne 1 ]]; then
    echo "Unexpected git checkout at $REPO; refusing to install unverified source." >&2
    exit 1
elif ! find_git; then
    echo "Note: no usable git found; keeping the existing checkout at $REPO as is."
elif [[ -n "${LOCALFLOW_REF:-}" ]]; then
    ref_status=0
    fetch_and_checkout_ref "$REPO" || ref_status=$?
    if [[ "$ref_status" == 1 ]]; then
        echo "Could not fetch $LOCALFLOW_REF from origin into $REPO." >&2
        exit 1
    elif [[ "$ref_status" != 0 ]]; then
        echo "Could not check out $LOCALFLOW_REF in $REPO (commit or stash conflicting local changes and rerun)." >&2
        exit 1
    fi
fi

cd "$REPO"

if [[ "$WITH_OLLAMA" -eq 1 ]]; then
    provision_ollama || true
fi

if [[ "$OS" == Darwin ]]; then
    install_mac_app
else
    install_linux_app
fi

if [[ "$NO_LAUNCH" -eq 1 ]]; then
    echo "Skipping launch."
    exit 0
fi

if [[ "$OS" == Darwin ]]; then
    echo "Opening LocalFlow..."
    open_error=""
    for ((attempt = 1; attempt <= 5; attempt++)); do
        if open_error="$(open "$HOME/Applications/LocalFlow.app" 2>&1)"; then
            exit 0
        fi
        if ((attempt < 5)); then sleep 2; fi
    done
    echo "Warning: LocalFlow is installed but could not be opened automatically${open_error:+ ($open_error)}." >&2
    echo "Open it from Applications -> LocalFlow (in your home folder)." >&2
    exit 0
fi

if [[ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]]; then
    echo "Opening LocalFlow..."
    nohup "$LINUX_DEST/bin/lf-desktop" >/dev/null 2>&1 &
else
    echo "No display found; run lf-desktop (or localflow-preview) from your desktop session."
fi
