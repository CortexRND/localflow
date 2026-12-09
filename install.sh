#!/bin/bash
set -euo pipefail

# The release a default install downloads and verifies. Keep synchronized
# with package metadata and the other release launchers.
LOCALFLOW_RELEASE="v0.2.7"
LOCALFLOW_VERSION="${LOCALFLOW_RELEASE#v}"
# Default installs trust only the release's source archive, checked against the
# release's SHA256SUMS. There is deliberately no pinned git commit: a release is
# tagged on the merge commit that contains this file, so that commit's hash
# cannot be written into this file in advance, and a fetched tag is never
# trusted to name the expected source.
# LOCALFLOW_RELEASE_BASE_URL is for testing only: it points the verified
# download at another copy of the release assets (e.g. a file:// directory).
RELEASE_BASE_URL="${LOCALFLOW_RELEASE_BASE_URL:-https://github.com/CortexRND/localflow/releases/download/$LOCALFLOW_RELEASE}"

usage() {
    cat <<EOF
Usage: install.sh [--no-ollama] [--ollama-model <tag>] [--no-launch] [--no-system-deps] [--uninstall] [--rollback] [--help]

Install LocalFlow on macOS or Linux. Piped installs use ~/.localflow/app.

Options:
  --no-ollama       Do not install or start Ollama, or pull a cleanup model
  --with-ollama     Install and start Ollama (the default; kept for
                    compatibility)
  --ollama-model <tag>
                    Ollama cleanup model to pull (default: $DEFAULT_OLLAMA_MODEL)
  --no-launch      Do not open the setup wizard after installation
  --no-system-deps  Skip Linux package-manager installs
  --uninstall      On macOS, remove either runtime's app bundles, the app
                    backup (~/.localflow/app-backup) and the LaunchAgent
  --rollback        On macOS, swap ~/Applications/LocalFlow.app with the copy
                    the previous install kept in ~/.localflow/app-backup (run
                    it again to undo); works offline
  -h, --help        Show this help

Environment:
  LOCALFLOW_RUNTIME       rust (macOS default), python (Linux default; macOS fallback)
  LOCALFLOW_UI             macOS with the Rust runtime only:
                           gpui (default) downloads the prebuilt LocalFlow app
                             for this Mac from the $LOCALFLOW_RELEASE release and
                             verifies its SHA-256; macOS 13 or later (or the
                             app's higher minimum), no
                             developer tools needed
                           legacy builds the previous AppKit app (lf-hub, with
                             screen-reader support) on this Mac; Rust and the
                             Xcode CLT are provisioned, CMake uses Homebrew
  LOCALFLOW_APP_ARCHIVE    Absolute path of a LocalFlow-<ver>-macos-<arch>.tar.gz
                           app archive (with its .sha256 beside it) to install
                           instead of the release download; not release-verified
  LOCALFLOW_NO_OLLAMA=1    Same as --no-ollama
  LOCALFLOW_WITH_OLLAMA=1  Same as --with-ollama
  LOCALFLOW_OLLAMA_MODEL   Same as --ollama-model
  LOCALFLOW_NO_LAUNCH=1    Same as --no-launch
  LOCALFLOW_HOME           Install location
  LOCALFLOW_REPO_URL       Git repository URL or local path (LOCALFLOW_REF git
                           installs only)
  LOCALFLOW_REF            Git ref to install instead of the pinned release
                           $LOCALFLOW_RELEASE: a branch (main, origin/main,
                           refs/heads/main), tag or full commit SHA. With
                           usable git it is always fetched from origin and
                           checked out detached at the fetched commit (an
                           archive install is replaced only after
                           clone/fetch/checkout succeed); else a codeload
                           tarball. A custom ref is NOT checksum-verified.
  LOCALFLOW_RELEASE_BASE_URL
                           Testing only: alternative location of the release
                           assets (localflow-$LOCALFLOW_VERSION.tar.gz, the macOS
                           app archives and SHA256SUMS)

By default, with or without git, the installer downloads
localflow-$LOCALFLOW_VERSION.tar.gz from the $LOCALFLOW_RELEASE GitHub release and
verifies it against the release's SHA256SUMS before unpacking. An existing
LocalFlow install at the destination, including an older git checkout, is
replaced only after verification succeeds; its .venv is kept. A replaced
checkout with a .git directory is never deleted: it is moved, with all local
changes, commits and stashes, to a sibling <name>.git-backup-<time>-<pid>
directory whose path is printed. A linked git worktree or submodule (.git is
a file) is never replaced: the installer stops and leaves it unchanged.
Git commits are
not pinned: the release tag points at the merge commit that contains this
script, whose hash cannot be known when the script is written.
Running install.sh from inside a git checkout installs that checkout as is.

On macOS, the native Rust app needs no Python or virtual environment. The
default app is LocalFlow-$LOCALFLOW_VERSION-macos-<arch>.tar.gz from the same release,
checked against the same SHA256SUMS before anything is replaced (integrity
against the release, not publisher identity: the app is ad-hoc signed). An
install from a git checkout or LOCALFLOW_REF never downloads the release's
app: it builds the app from that source, which needs full Xcode. The previous
app and login agent are kept in ~/.localflow/app-backup; macOS may ask again
for Microphone, Accessibility and Input Monitoring because the app changed.
LOCALFLOW_UI=legacy needs the Xcode Command Line Tools; accept the dialog when
prompted. For the Python app, run LOCALFLOW_RUNTIME=python bash install.sh; it
can provision Python using uv.

By default the installer also installs and starts Ollama and pulls the
$DEFAULT_OLLAMA_MODEL cleanup model. Any failure there (offline, no Homebrew,
no sudo) only prints a warning: LocalFlow is installed either way, and
cleanup can be set up later in the app.
EOF
}

# The small local cleanup model provisioned by default (models.FAST_CLEANUP_MODEL).
DEFAULT_OLLAMA_MODEL="qwen2.5:1.5b"
WITH_OLLAMA=1
OLLAMA_MODEL="${LOCALFLOW_OLLAMA_MODEL:-$DEFAULT_OLLAMA_MODEL}"
NO_LAUNCH=0
NO_SYSTEM_DEPS=0
UNINSTALL=0
ROLLBACK=0
RUNTIME="${LOCALFLOW_RUNTIME-python}"
case "$RUNTIME" in
    python|rust) ;;
    *) echo "Invalid LOCALFLOW_RUNTIME: $RUNTIME (expected python or rust)." >&2; exit 2 ;;
esac
OS="$(uname -s)"
if [[ "${LOCALFLOW_RUNTIME+x}" != x && "$OS" == Darwin ]]; then RUNTIME=rust; fi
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

# Which native app the Rust runtime installs on macOS: the GPUI app
# (lf-desktop, prebuilt) or the legacy AppKit app (lf-hub, built here).
UI="${LOCALFLOW_UI-gpui}"
# Not for --uninstall / --rollback, which never use it.
if [[ "$OS" == Darwin && "$RUNTIME" == rust && "$UNINSTALL" != 1 && "$ROLLBACK" != 1 ]]; then
    case "$UI" in
        gpui|legacy) ;;
        *) echo "Invalid LOCALFLOW_UI: $UI (expected gpui or legacy)." >&2; exit 2 ;;
    esac
fi
if [[ "$UNINSTALL" == 1 && "$ROLLBACK" == 1 ]]; then
    echo "--uninstall and --rollback cannot be combined." >&2
    exit 2
fi

if [[ -n "${LOCALFLOW_REF:-}" ]]; then
    echo "Warning: LOCALFLOW_REF=$LOCALFLOW_REF is a custom ref; its source is not checksum-verified." >&2
fi

PYTHON=""
USE_UV=0
GIT_REF_INSTALLED=0
HAVE_BREW=0

# --- The macOS app (~/Applications/LocalFlow.app) ------------------------------
# One transactional routine installs either native app (the prebuilt GPUI app
# or the legacy lf-hub built here): stage beside the destination, stop the
# running app, swap, restart the login agent, and on any failure put the
# previous bundle and agent back. The replaced bundle and agent are kept in
# ~/.localflow/app-backup for --rollback.
APP_DIR="$HOME/Applications"
APP="$APP_DIR/LocalFlow.app"
APP_ID=com.cortexrnd.localflow.app
AGENT_LABEL=com.cortexrnd.localflow
AGENT_PLIST="$HOME/Library/LaunchAgents/$AGENT_LABEL.plist"
APP_BACKUP="$HOME/.localflow/app-backup"
PREVIEW_APP="$APP_DIR/LocalFlow Preview.app"
PREVIEW_ID=com.cortexrnd.localflow.desktop-preview
PERMISSIONS_NOTE="macOS may ask again for Microphone, Accessibility and Input Monitoring because the app's signature changed. If the hotkey or paste still fails, remove the old LocalFlow entry in System Settings > Privacy & Security and add it again."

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
        app_die "LocalFlow's default app needs macOS $DEFAULT_APP_MIN_MACOS or later; this Mac runs $system. Use LOCALFLOW_UI=legacy or LOCALFLOW_RUNTIME=python. Nothing was changed."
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
# then the live app's, then the backup's. Older helpers (v0.2.5 lf-hub bundles)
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

# Start the installed app's login agent (contract C5): the one restart line
# for lf-desktop (default) and lf-hub (LOCALFLOW_UI=legacy).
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
    # earlier release with LOCALFLOW_UI=legacy) lacks it. Then use the newest
    # helper that has it (copied, since the live app's copy moves below); with
    # none, the old helper's restart-rust stops the old lf-hub after the swap,
    # as every install before v0.2.6 did.
    if grep -q 'stop-app)' "$helper"; then
        stop_helper="$helper"
    elif stop_helper="$(newest_helper)"; then
        cp "$stop_helper" "$work/stop_launchagent.sh" \
            || { rm -rf "$work"; app_die "Could not copy the login-agent helper; nothing was changed."; }
        stop_helper="$work/stop_launchagent.sh"
    else
        stop_helper=""
    fi
    # The old app (lf-hub and its speech helper, or lf-desktop) must exit
    # before its bundle moves. From here on, a failure before the swap
    # reloads the stopped app's login agent.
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

# --rollback: swap the live app with the backup; the live app becomes the new
# backup, so a second --rollback undoes the first. Works offline.
rollback_app() {
    local saved="$APP_BACKUP/LocalFlow.app" work helper exe had_app=0
    [[ "$OS" == Darwin ]] || app_die "--rollback currently supports macOS only."
    if [[ ! -d "$saved" || -L "$saved" ]]; then
        echo "No previous LocalFlow app to roll back to ($saved does not exist); nothing was changed." >&2
        echo "To reinstall instead: bash install.sh (default app), LOCALFLOW_UI=legacy bash install.sh (legacy app) or LOCALFLOW_RUNTIME=python bash install.sh." >&2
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
    # Nothing leaves the backup until the live app is stopped and moved
    # aside: a failure before that changes nothing (the stopped app's login
    # agent is reloaded).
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
                # Put the app being restored back into the backup first:
                # restore_previous_app moves whatever is at $APP into $work
                # and deletes it.
                if ! mv "$APP" "$saved"; then
                    rollback_stuck "$work" "$saved"
                fi
                restore_previous_app "$work"
            fi
            # Saved without a login agent (start at login was off): keep the
            # restored app running, but do not start it at login.
            if [[ ! -f "$work/saved-agent.plist" ]]; then
                bash "$helper" disable-autostart >/dev/null
            fi
            ;;
        *)
            # A Python app: restore the login agent saved with it, if any.
            restore_agent_file "$work/saved-agent.plist" || true
            ;;
    esac
    rm -f "$work/saved-agent.plist"
    # The backup's Preview stays with the backup (publish_app_backup below
    # replaces the whole directory); it leaves it only now, after the swap.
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

if [[ "$UNINSTALL" == 1 ]]; then
    [[ "$OS" == Darwin ]] || { echo "--uninstall currently supports macOS only." >&2; exit 1; }
    rm -f "$HOME/Library/LaunchAgents/com.cortexrnd.localflow.plist"
    # End the app's processes before its bundle is deleted. The agent file is
    # already gone; stop-app boots out a job still loaded for this app, so
    # launchd does not respawn what it stops.
    uninstall_helper="$(newest_helper)" || uninstall_helper=""
    if [[ -d "$APP" && -n "$uninstall_helper" ]]; then
        bash "$uninstall_helper" stop-app "$APP" \
            || echo "Warning: could not stop the running LocalFlow app; quit it if it is still open." >&2
    fi
    rm -rf "$HOME/Applications/LocalFlow.app" "$HOME/Applications/LocalFlow Setup.app"
    # The former separate GPUI download, when it is ours (never a foreign app).
    if [[ -d "$PREVIEW_APP" && ! -L "$PREVIEW_APP" \
        && "$(plist_value "$PREVIEW_APP/Contents/Info.plist" CFBundleIdentifier)" == "$PREVIEW_ID" ]]; then
        if [[ -n "${uninstall_helper:-}" ]]; then
            bash "$uninstall_helper" stop-app "$PREVIEW_APP" >/dev/null 2>&1 || true
        fi
        rm -rf "$PREVIEW_APP"
    fi
    rm -rf "$APP_BACKUP"
    echo "Removed LocalFlow app bundles, the app backup and autostart; settings, models and agent backups retained."
    if [[ "${LOCALFLOW_SKIP_LAUNCHCTL:-0}" != 1 ]]; then
        launchctl bootout "gui/$(id -u)/com.cortexrnd.localflow" >/dev/null 2>&1 || true
    fi
    exit 0
fi
if [[ "$ROLLBACK" == 1 ]]; then
    rollback_app
    exit 0
fi
if [[ "$OS" == Darwin && "$RUNTIME" == rust ]]; then
    # Refuse a foreign ~/Applications/LocalFlow.app before downloading anything.
    refuse_foreign_app
    if [[ "$UI" == gpui ]]; then require_default_app_macos; fi
fi
if [[ "$RUNTIME" == rust && "$OS" != Darwin ]]; then
    echo "LOCALFLOW_RUNTIME=rust currently supports macOS only." >&2
    exit 1
fi

install_linux_system_deps() {
    local -a wayland_packages=()
    local -a packages=()
    if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
        wayland_packages=(wtype)
    fi

    if command -v apt-get >/dev/null 2>&1; then
        packages=(git python3 python3-venv python3-tk libportaudio2 ffmpeg
            xdotool libnotify-bin pulseaudio-utils "${wayland_packages[@]}")
        echo "Running: sudo apt-get update"
        sudo apt-get update
        printf 'Running: sudo apt-get install -y %s\n' "${packages[*]}"
        sudo apt-get install -y "${packages[@]}"
    elif command -v dnf >/dev/null 2>&1; then
        packages=(git python3 python3-tkinter portaudio ffmpeg-free xdotool
            libnotify pulseaudio-utils "${wayland_packages[@]}")
        printf 'Running: sudo dnf install -y %s\n' "${packages[*]}"
        sudo dnf install -y "${packages[@]}"
    elif command -v pacman >/dev/null 2>&1; then
        packages=(git python tk portaudio ffmpeg xdotool libnotify libpulse
            "${wayland_packages[@]}")
        printf 'Running: sudo pacman --needed --noconfirm -S %s\n' "${packages[*]}"
        sudo pacman --needed --noconfirm -S "${packages[@]}"
    elif command -v zypper >/dev/null 2>&1; then
        packages=(git python3 python3-tk portaudio ffmpeg xdotool
            libnotify-tools pulseaudio-utils "${wayland_packages[@]}")
        printf 'Running: sudo zypper install -y %s\n' "${packages[*]}"
        sudo zypper install -y "${packages[@]}"
    else
        echo "Unknown package manager. Install git, Python 3.11+ with tkinter and venv support,"
        echo "PortAudio, ffmpeg, xdotool, libnotify, and PulseAudio utilities."
        if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
            echo "Wayland detected; also install wtype."
        fi
    fi
}

find_linux_python() {
    local candidate
    for candidate in python3.13 python3.12 python3.11 python3; do
        if command -v "$candidate" >/dev/null 2>&1 \
            && "$candidate" -c \
                'import sys, tkinter; raise SystemExit(sys.version_info < (3, 11))' \
                >/dev/null 2>&1; then
            PYTHON="$candidate"
            return 0
        fi
    done
    return 1
}

# True when the Xcode Command Line Tools are installed. /usr/bin/git and
# /usr/bin/python3 are shims that pop up an install dialog without them.
mac_has_clt() {
    xcode-select -p >/dev/null 2>&1
}

# Succeeds when the executable at $1 is safe to invoke on macOS.
mac_exec_allowed() {
    if [[ "$1" == /usr/bin/* ]] && ! mac_has_clt; then
        return 1
    fi
    return 0
}

find_mac_python() {
    local candidate resolved
    for candidate in python3.14 python3.13 python3.12 python3.11 python3; do
        resolved="$(command -v "$candidate" 2>/dev/null)" || continue
        mac_exec_allowed "$resolved" || continue
        if "$resolved" -c \
            'import sys; raise SystemExit(sys.version_info < (3, 11))' \
            >/dev/null 2>&1; then
            PYTHON="$resolved"
            return 0
        fi
    done
    return 1
}

find_git() {
    local resolved
    resolved="$(command -v git 2>/dev/null)" || return 1
    if [[ "$OS" == "Darwin" ]] && ! mac_exec_allowed "$resolved"; then
        return 1
    fi
    return 0
}

ensure_uv() {
    export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
    if ! command -v uv >/dev/null 2>&1; then
        echo "Installing uv for this user."
        curl -fsSL https://astral.sh/uv/install.sh | sh
        export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
    fi
    if ! command -v uv >/dev/null 2>&1; then
        echo "uv installation failed or uv is not on PATH." >&2
        exit 1
    fi
    uv python install 3.12
    USE_UV=1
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

# Succeed when directory $1 is a git checkout of LocalFlow: it has .git and a
# pyproject.toml declaring name = "localflow". Only such a checkout may be
# replaced by the verified release archive.
is_localflow_checkout() {
    local line pattern="^[[:space:]]*name[[:space:]]*=[[:space:]]*[\"']localflow[\"'][[:space:]]*(#.*)?\$"
    [[ -e "$1/.git" && -f "$1/pyproject.toml" ]] || return 1
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%$'\r'}"
        if [[ "$line" =~ $pattern ]]; then
            return 0
        fi
    done <"$1/pyproject.toml"
    return 1
}

# Print an unused path next to directory $1 for preserving a replaced git
# checkout: <name>.git-backup-<timestamp>-<pid>[-<n>]. Needs neither git nor
# any tool beyond date (optional).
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
# has a .git FILE: it is a linked worktree or submodule whose git metadata and
# bookkeeping live elsewhere, so moving it aside would break both. Nothing in
# $REPO (files, index, .venv) or its repository is changed.
refuse_linked_git_replacement() {
    [[ -f "$REPO/.git" ]] || return 0
    if [[ -n "${1:-}" ]]; then rm -rf "$1"; fi
    echo "Refusing to replace $REPO: its .git is a file, so it is a linked git worktree or submodule." >&2
    echo "Moving it would break its repository's worktree/submodule bookkeeping; $REPO was left unchanged." >&2
    echo "Save your work, then remove it with git (git worktree remove, or git submodule deinit), or set LOCALFLOW_HOME to another directory." >&2
    exit 1
}

# Replace $REPO with the fully prepared source in $1/src (staging directory $1,
# a sibling of $REPO), keeping the existing .venv, then remove $1.
# A replaced checkout with a .git directory is never deleted: it is renamed,
# intact, to a sibling backup whose path is printed. A linked worktree or
# submodule (.git file) is refused before anything is moved. A failed
# replacement restores the previous directory and its .venv.
publish_staged_source() {
    local tmp="$1" previous backup="" venv_moved=0
    refuse_linked_git_replacement "$tmp"
    if [[ -e "$REPO" ]]; then
        previous="$tmp/previous"
        if [[ -e "$REPO/.git" || -L "$REPO/.git" ]]; then
            # Uncommitted, staged and untracked files, unpushed commits,
            # stashes and git metadata all live here: keep the whole tree.
            backup="$(git_backup_path "$REPO")"
            previous="$backup"
            if [[ -d "$REPO/.venv" ]]; then
                echo "Backing up the existing git checkout at $REPO to $backup (its .venv is reused by the new install)."
            else
                echo "Backing up the existing git checkout at $REPO to $backup."
            fi
        fi
        if [[ -d "$REPO/.venv" ]]; then
            if ! mv "$REPO/.venv" "$tmp/src/.venv"; then
                rm -rf "$tmp"
                echo "Could not move $REPO/.venv; $REPO was left unchanged." >&2
                exit 1
            fi
            venv_moved=1
        fi
        if ! mv "$REPO" "$previous"; then
            if [[ "$venv_moved" == 1 && ! -e "$REPO/.venv" ]]; then
                mv "$tmp/src/.venv" "$REPO/.venv" || {
                    echo "Could not restore $REPO/.venv; it remains at $tmp/src/.venv" >&2
                    exit 1
                }
            fi
            rm -rf "$tmp"
            echo "Could not move $REPO aside${backup:+ to $backup}; $REPO was left unchanged." >&2
            exit 1
        fi
        if ! mv "$tmp/src" "$REPO"; then
            if ! mv "$previous" "$REPO"; then
                # Keep $tmp: it may hold the previous install or its .venv.
                echo "Could not replace $REPO or restore it; the previous install is at $previous" >&2
                if [[ "$venv_moved" == 1 ]]; then
                    echo "Its .venv is at $tmp/src/.venv" >&2
                fi
                exit 1
            fi
            if [[ "$venv_moved" == 1 ]] && ! mv "$tmp/src/.venv" "$REPO/.venv"; then
                echo "Restored $REPO but not its .venv; it remains at $tmp/src/.venv" >&2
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

# Download the source tarball into $REPO, replacing older source but keeping .venv.
# Without LOCALFLOW_REF this is the pinned release asset, verified against the
# release's SHA256SUMS; a custom LOCALFLOW_REF uses GitHub's unverified codeload.
# A replaced checkout with a .git directory is never deleted: it is renamed,
# intact, to a sibling backup whose path is printed; a linked worktree or
# submodule (.git file) is refused. Everything is downloaded and verified
# before $REPO is touched, and
# a failed replacement restores the previous directory and its .venv.
install_tarball() {
    local parent tmp url asset=""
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
    if ! tar -xzf "$tmp/source.tar.gz" -C "$tmp/src" --strip-components=1 \
        || [[ ! -f "$tmp/src/pyproject.toml" ]]; then
        rm -rf "$tmp"
        echo "Could not download LocalFlow from $url" >&2
        exit 1
    fi
    : >"$tmp/src/.localflow-tarball"
    publish_staged_source "$tmp"
}

# Replace an archive install at $REPO with a git checkout of LOCALFLOW_REF
# (unverified), cloned from LOCALFLOW_REPO_URL. The clone, fetch and checkout
# all happen in a staging directory next to $REPO; $REPO and its .venv are
# only touched after they succeed, and a git failure exits without falling
# back to an archive.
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
    if [[ "$status" != 0 || ! -f "$tmp/src/pyproject.toml" ]]; then
        rm -rf "$tmp"
        echo "Could not check out $LOCALFLOW_REF from $url; $REPO was left unchanged." >&2
        exit 1
    fi
    publish_staged_source "$tmp"
    GIT_REF_INSTALLED=1
}

# In git checkout $1, always fetch LOCALFLOW_REF from origin and check out the
# freshly fetched commit detached (FETCH_HEAD), never a stale local branch or
# remote-tracking ref. origin/<name> and refs/remotes/origin/<name> name
# origin's own branch <name>, so that is what is fetched; branch names,
# refs/heads/<name>, tags and full commit SHAs are fetched as given.
# Returns 1 if the fetch fails and 2 if the checkout fails.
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

APP_HINTS="Use LOCALFLOW_UI=legacy bash install.sh (the AppKit app, built on this Mac) or LOCALFLOW_RUNTIME=python bash install.sh."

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
        *) echo "LocalFlow's default app is built for arm64 and x86_64 Macs only; this Mac reports $(uname -m). $APP_HINTS" >&2; return 1 ;;
    esac
}

# Build the app archive from the source in $REPO (a checkout or LOCALFLOW_REF
# install, never the pinned release) into $1/build. GPUI compiles Metal shaders,
# which needs full Xcode; nothing is provisioned on this path.
build_app_archive() {
    local out="$1/build" missing=""
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
    command -v cargo >/dev/null 2>&1 || missing="$missing cargo"
    command -v cmake >/dev/null 2>&1 || missing="$missing cmake"
    xcrun -sdk macosx -f metal >/dev/null 2>&1 || missing="$missing Xcode's Metal compiler (xcrun -sdk macosx -f metal)"
    if [[ -n "$missing" ]]; then
        echo "Building LocalFlow's app from the source in $REPO needs full Xcode (not only the Command Line Tools), Rust and CMake; missing:$missing." >&2
        echo "Install Xcode and rerun, or use LOCALFLOW_UI=legacy (the AppKit app, needs only the Command Line Tools), or set LOCALFLOW_APP_ARCHIVE to an absolute LocalFlow-<ver>-macos-<arch>.tar.gz with its .sha256 beside it." >&2
        return 1
    fi
    echo "Building LocalFlow's app from $REPO (this takes a while)..."
    bash "$REPO/scripts/build_gpui_package.sh" "$out" || return 1
}

# Fetch and checksum the app archive into staging directory $1; print the
# verified archive path and its name. Sources, in order: LOCALFLOW_APP_ARCHIVE
# (local build, sidecar-verified), a build of a checkout/LOCALFLOW_REF source,
# else the pinned release asset verified against the release's SHA256SUMS.
fetch_app_archive() {
    local work="$1" arch name url archive sums found
    if [[ -n "${LOCALFLOW_APP_ARCHIVE:-}" ]]; then
        archive="$LOCALFLOW_APP_ARCHIVE"
        name="${archive##*/}"
        [[ "$archive" == /* && -f "$archive" ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE must be the absolute path of an app archive: $archive" >&2; return 1; }
        [[ "$name" =~ ^LocalFlow-[0-9]+\.[0-9]+\.[0-9]+-macos-(arm64|x86_64)\.tar\.gz$ ]] \
            || { echo "LOCALFLOW_APP_ARCHIVE is not named LocalFlow-<ver>-macos-<arch>.tar.gz: $name" >&2; return 1; }
        # An x86_64 app would pass its --version check under Rosetta.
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

# Unpack app archive $2 (file name $3) into staging directory $1 as
# $1/LocalFlow.app after checking every member: under LocalFlow.app, no
# absolute/parent/dot path, control character or backslash, and only regular
# files and directories (no link, device or FIFO).
unpack_app_archive() {
    local work="$1" archive="$2" name="$3" names verbose member line odd
    names="$(tar -tzf "$archive")" || { echo "$name is not a readable gzip tar archive." >&2; return 1; }
    verbose="$(tar -tvzf "$archive")" || { echo "$name is not a readable gzip tar archive." >&2; return 1; }
    [[ -n "$names" ]] || { echo "$name is empty." >&2; return 1; }
    [[ "$(printf '%s\n' "$names" | wc -l)" -eq "$(printf '%s\n' "$verbose" | wc -l)" ]] \
        || { echo "$name has member names spanning lines." >&2; return 1; }
    while IFS= read -r member; do
        member="${member%/}"
        [[ "$member" == LocalFlow.app || "$member" == LocalFlow.app/* ]] \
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
    [[ "$(ls -A "$work/unpack")" == LocalFlow.app ]] || { echo "$name does not unpack to exactly LocalFlow.app." >&2; return 1; }
    mv "$work/unpack/LocalFlow.app" "$work/LocalFlow.app" && rmdir "$work/unpack"
}

# Check the unpacked default app $1/LocalFlow.app (archive name $2) before it
# replaces anything: identity, version, runtime marker, login-agent helper,
# minimum macOS, signature, and that lf-desktop starts and reports its version.
check_app_bundle() {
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
        echo "LocalFlow's default app needs macOS $minimum or later; this Mac runs $system. Use LOCALFLOW_UI=legacy or LOCALFLOW_RUNTIME=python." >&2
        return 1
    fi
    codesign --verify --deep --strict "$new" || { echo "$name's code signature does not verify." >&2; return 1; }
    # Proves the executable and its bundled libraries load here; prints only
    # the version and touches no LocalFlow data (HOME is the staging directory).
    if ! reported="$(env -i PATH=/usr/bin:/bin HOME="$work" LANG=C "$new/Contents/MacOS/lf-desktop" --version 2>"$work/version.err")"; then
        cat "$work/version.err" >&2
        echo "lf-desktop from $name does not start on this Mac (see above). $APP_HINTS" >&2
        return 1
    fi
    [[ "$reported" == "lf-desktop $version" ]] \
        || { echo "lf-desktop reports '$reported', expected 'lf-desktop $version'." >&2; return 1; }
    rm -f "$work/version.err"
}

# Install the Rust runtime's app: the prebuilt GPUI app by default, or the
# legacy AppKit app built here (LOCALFLOW_UI=legacy). Every check runs on a
# staged copy; the live app and agent change only in swap_in_app.
install_native_app() {
    local work fetched archive name
    refuse_foreign_app
    mkdir -p "$APP_DIR"
    work="$(mktemp -d "$APP_DIR/.localflow-app-install.XXXXXX")"
    if [[ "$UI" == legacy ]]; then
        if ! bash scripts/build_rust_app.sh "$work/LocalFlow.app"; then
            rm -rf "$work"
            app_die "Could not build the legacy LocalFlow app; the existing install was left unchanged."
        fi
        swap_in_app "$work" lf-hub
        return
    fi
    if ! fetched="$(fetch_app_archive "$work")"; then
        rm -rf "$work"
        exit 1
    fi
    archive="$(printf '%s\n' "$fetched" | sed -n 1p)"
    name="$(printf '%s\n' "$fetched" | sed -n 2p)"
    if ! unpack_app_archive "$work" "$archive" "$name" || ! check_app_bundle "$work" "$name"; then
        rm -rf "$work"
        app_die "Refusing to install $name; the existing install was left unchanged."
    fi
    rm -f "$archive"
    swap_in_app "$work" lf-desktop
}

if [[ "$OS" == Darwin ]]; then
    for brew_dir in /opt/homebrew/bin /usr/local/bin; do
        if [[ -x "$brew_dir/brew" ]]; then export PATH="$PATH:$brew_dir"; fi
    done
fi
if [[ "$OS" == "Darwin" && "$RUNTIME" == rust && "$UI" == gpui ]]; then
    : # The default app is prebuilt and checksum-verified: no developer tools.
elif [[ "$OS" == "Darwin" && "$RUNTIME" == rust ]]; then
    # LOCALFLOW_UI=legacy builds the AppKit app (lf-hub) on this Mac.
    if ! mac_has_clt; then
        echo "Opening Apple's Xcode Command Line Tools installer. Click Install and accept the license; waiting up to 30 minutes..."
        if ! xcode-select --install; then
            echo "Could not start Xcode Command Line Tools installation. Run xcode-select --install, complete installation, then rerun LocalFlow." >&2
            exit 1
        fi
        for ((attempt = 0; attempt < 180; attempt++)); do
            if mac_has_clt; then break; fi
            sleep 10
        done
        mac_has_clt || { echo "Timed out waiting for Xcode Command Line Tools. Complete the Apple installer, then rerun LocalFlow." >&2; exit 1; }
    fi
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
    if ! command -v cargo >/dev/null 2>&1 || ! cargo --version >/dev/null 2>&1; then
        echo "Installing Rust (stable, minimal profile) for this user..."
        rustup_installer="$(mktemp)"
        if ! curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs -o "$rustup_installer" \
            || ! sh "$rustup_installer" -y --profile minimal --default-toolchain stable; then
            rm -f "$rustup_installer"
            echo "Rust installation failed. Check your internet connection and rerun LocalFlow (https://rustup.rs)." >&2
            exit 1
        fi
        rm -f "$rustup_installer"
        if ! command -v cargo >/dev/null 2>&1 || ! cargo --version >/dev/null 2>&1; then
            echo "Rust installation completed but Cargo is unavailable; check CARGO_HOME and rerun LocalFlow." >&2
            exit 1
        fi
    fi
    if ! command -v cmake >/dev/null 2>&1; then
        if command -v brew >/dev/null 2>&1; then
            echo "Installing CMake..."
            brew install cmake || { echo "CMake installation failed. Check Homebrew and rerun LocalFlow." >&2; exit 1; }
        else
            echo "LOCALFLOW_RUNTIME=rust requires CMake; install cmake (https://cmake.org/download/) or install Homebrew and rerun." >&2
            exit 1
        fi
    fi
elif [[ "$OS" == "Darwin" ]]; then
    if command -v brew >/dev/null 2>&1; then
        HAVE_BREW=1
    fi
    if [[ "$HAVE_BREW" -eq 0 ]] || ! find_mac_python; then
        echo "Using a uv-managed Python 3.12 (no Homebrew, or no Python 3.11+ found)."
        ensure_uv
    fi
    if ! command -v ffmpeg >/dev/null 2>&1; then
        if [[ "$HAVE_BREW" -eq 1 ]]; then
            echo "Installing ffmpeg..."
            brew install ffmpeg
        else
            echo "Note: ffmpeg was not installed (Homebrew not found)."
            echo "It is only needed to decode audio uploaded through the web page;"
            echo "dictation works without it. Install later with: brew install ffmpeg"
        fi
    fi
elif [[ "$OS" == "Linux" ]]; then
    if [[ "$NO_SYSTEM_DEPS" -eq 1 ]]; then
        echo "Skipping Linux system dependency installation."
    else
        install_linux_system_deps
    fi
    if ! find_linux_python; then
        echo "No Python 3.11+ with tkinter found; installing uv for this user."
        ensure_uv
    fi
else
    echo "LocalFlow's installer supports macOS and Linux." >&2
    exit 1
fi

SCRIPT_SOURCE="${BASH_SOURCE[0]:-}"
SCRIPT_DIR=""
FROM_CHECKOUT=0
if [[ -n "$SCRIPT_SOURCE" && -f "$SCRIPT_SOURCE" ]]; then
    SCRIPT_DIR="$(cd -- "$(dirname -- "$SCRIPT_SOURCE")" && pwd)"
fi
if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/pyproject.toml" \
    && -e "$SCRIPT_DIR/.git" ]]; then
    REPO="$SCRIPT_DIR"
    FROM_CHECKOUT=1
else
    REPO="${LOCALFLOW_HOME:-$HOME/.localflow/app}"
    if [[ -n "${LOCALFLOW_REF:-}" ]]; then
        # Custom ref (unverified): use git when available, else codeload.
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
        # Default installs never trust git: an older managed git checkout is
        # replaced by the verified release archive (keeping .venv), and only
        # after the download passes its SHA256SUMS check. The checkout itself
        # is moved to a sibling backup, never deleted. A linked worktree or
        # submodule is refused before anything is downloaded.
        refuse_linked_git_replacement
        echo "Existing git checkout at $REPO will be replaced by the $LOCALFLOW_RELEASE release archive once it passes SHA256SUMS verification (.venv is kept; the checkout is backed up next to it)."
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
    # Unreachable by design: default managed installs are archive installs.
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
if [[ "$RUNTIME" == python ]]; then
EXTRAS=""
if [[ "$OS" == "Darwin" ]]; then
    if [[ "$(uname -m)" == "arm64" ]]; then
        EXTRAS="[mlx,parakeet,menubar,macos-permissions]"
    else
        EXTRAS="[macos-permissions]"
    fi
fi
if [[ "$USE_UV" -eq 1 ]]; then
    uv venv --allow-existing --python 3.12 .venv
    if [[ "$OS" == "Linux" ]] \
        && ! .venv/bin/python -c 'import tkinter' >/dev/null 2>&1; then
        echo "The uv-managed Python does not include tkinter." >&2
        exit 1
    fi
    uv pip install --python .venv/bin/python --upgrade pip
    uv pip install --python .venv/bin/python -e ".${EXTRAS}"
else
    "$PYTHON" -m venv .venv
    if [[ "$OS" == "Linux" ]] \
        && ! .venv/bin/python -c 'import tkinter' >/dev/null 2>&1; then
        echo "Python 3.11+ with tkinter is required." >&2
        exit 1
    fi
    .venv/bin/python -m pip install --upgrade pip
    .venv/bin/pip install -e ".${EXTRAS}"
fi
fi

if [[ "$WITH_OLLAMA" -eq 1 ]]; then
    provision_ollama || true
fi

if [[ "$RUNTIME" == rust ]]; then
    install_native_app
elif [[ "$OS" == "Linux" ]]; then
    mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"
    ln -sfn "$REPO/.venv/bin/lf" "$HOME/.local/bin/lf"
    case ":${PATH}:" in
        *":$HOME/.local/bin:"*) ;;
        *) echo "Warning: add $HOME/.local/bin to PATH to use the lf command." >&2 ;;
    esac

    desktop_exec() {
        local executable="$1"
        executable="${executable//\\/\\\\}"
        executable="${executable//\"/\\\"}"
        printf '"%s"' "$executable"
    }
    {
        printf '[Desktop Entry]\nType=Application\nName=LocalFlow\n'
        printf 'Exec=%s\nTerminal=false\nCategories=Utility;Accessibility;\n' \
            "$(desktop_exec "$REPO/.venv/bin/localflow")"
    } >"$HOME/.local/share/applications/localflow.desktop"
    {
        printf '[Desktop Entry]\nType=Application\nName=LocalFlow Setup\n'
        printf 'Exec=%s setup\nTerminal=false\nCategories=Utility;Accessibility;\n' \
            "$(desktop_exec "$REPO/.venv/bin/lf")"
    } >"$HOME/.local/share/applications/localflow-setup.desktop"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$HOME/.local/share/applications"
    fi
elif [[ "$OS" == "Darwin" ]]; then
    app="$HOME/Applications/LocalFlow.app"
    native_app=0
    # A release before v0.2.6 (LOCALFLOW_REF) ships a helper without stop-app
    # whose restore-python ignores an lf-desktop agent, which would be left
    # pointing at the deleted app: then use the newest helper available.
    launch_helper=scripts/macos_launchagent.sh
    if [[ -f "$launch_helper" ]] && ! grep -q 'stop-app)' "$launch_helper"; then
        launch_helper="$(newest_helper)" || launch_helper=scripts/macos_launchagent.sh
    fi
    # Switching back to Python replaces a native app. The probe uses only the
    # standard library and mirrors localflow.appbundle.is_native_app, because
    # LOCALFLOW_REF can install an older Python release without that helper; a
    # failed probe prints nothing, so nothing is deleted.
    native_probe='import sys, os, plistlib; p=sys.argv[1]; path=os.path.join(p, "Contents", "Info.plist"); info=plistlib.load(open(path, "rb")) if os.path.exists(path) else {}; exec_file=info.get("CFBundleExecutable") if isinstance(info, dict) else None; native=isinstance(info, dict) and info.get("LocalFlowRuntime") == "rust" or exec_file in ("lf-hub", "lf-desktop") or (not isinstance(exec_file, str) and any(os.path.lexists(os.path.join(p, "Contents", "MacOS", n)) for n in ("lf-hub", "lf-desktop"))); print("native" if native else "python")'
    if [[ "$(.venv/bin/python -c "$native_probe" "$app" 2>/dev/null || true)" == native ]]; then
        # The native app (lf-hub or lf-desktop, and its speech helper) must
        # exit before its bundle is deleted, and before the Python login
        # agent starts: a native app still holding the dictation lock would
        # make Python exit at once, and launchd does not restart a clean exit.
        if [[ -f "$launch_helper" ]] && ! bash "$launch_helper" stop-app "$app"; then
            echo "Warning: could not stop the running LocalFlow app; quit it if it is still open." >&2
        fi
        native_app=1
    fi
    if [[ -f "$launch_helper" ]]; then
        bash "$launch_helper" restore-python "$REPO/.venv/bin/localflow"
    fi
    if [[ "$native_app" == 1 ]]; then
        rm -rf "$app"
    fi
    .venv/bin/lf setup install-app
fi

if [[ "$NO_LAUNCH" -eq 1 ]]; then
    echo "Skipping setup launch."
    exit 0
fi

if [[ "$OS" == "Darwin" ]]; then
    # First run routes to the setup window; later runs open the Hub. The
    # install already succeeded (build and setup failures exited above), so a
    # failed open -- e.g. LaunchServices error -600 while the login agent's copy
    # is still starting -- is retried briefly, then only reported.
    echo "Opening LocalFlow..."
    open_error=""
    for ((attempt = 1; attempt <= 5; attempt++)); do
        if open_error="$(open "$HOME/Applications/LocalFlow.app" 2>&1)"; then
            exit 0
        fi
        if ((attempt < 5)); then sleep 2; fi
    done
    echo "Warning: LocalFlow is installed but could not be opened automatically${open_error:+ ($open_error)}." >&2
    echo "Open it from Applications → LocalFlow (in your home folder)." >&2
    exit 0
fi

echo "Opening LocalFlow Setup..."
exec .venv/bin/lf setup
