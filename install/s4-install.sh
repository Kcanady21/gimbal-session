#!/bin/bash
# S4 install: the update gate, its apt backstop, the unattended-upgrades
# blacklist, and the updated gimbal/mango-update. Kyle runs this with sudo.
#
#   sudo ./install/s4-install.sh            install
#   sudo ./install/s4-install.sh --dry-run  print only, change nothing
#
# Not installed here (S5): the systemd user units, the Gimbal session entry and
# the portal/ProtonPlus drop-ins.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
SESSION_REPO="$(cd "$SCRIPT_DIR/.." && pwd)"
UPDATE_REPO="$(cd "$SESSION_REPO/../gimbal-update" && pwd)"
DRY=0

usage() {
    printf 'usage: %s [--dry-run]\n' "$0" >&2
    exit 2
}

for arg in "$@"; do
    case "$arg" in
        --dry-run | --check) DRY=1 ;;
        *) usage ;;
    esac
done

step() { printf '\n==> %s\n' "$*"; }

do_cmd() {
    if [ "$DRY" = 1 ]; then
        printf '    would:'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

require_root() {
    if [ "$DRY" = 1 ]; then
        return 0
    fi
    if [ "$(id -u)" -ne 0 ]; then
        printf 'ERROR: run this with sudo\n' >&2
        exit 1
    fi
}

refuse_dirty() {
    local repo="$1" changes
    if ! git -C "$repo" rev-parse --git-dir >/dev/null 2>&1; then
        printf 'ERROR: %s is not a git repository\n' "$repo" >&2
        exit 1
    fi
    changes="$(git -C "$repo" status --porcelain --untracked-files=no)"
    if [ -n "$changes" ]; then
        printf 'ERROR: %s has uncommitted changes:\n%s\n' "$repo" "$changes" >&2
        exit 1
    fi
    printf '    %s at %s\n' "$repo" "$(git -C "$repo" rev-parse --short HEAD)"
}

require_file() {
    if [ ! -f "$1" ]; then
        printf 'ERROR: missing %s\n' "$1" >&2
        exit 1
    fi
}

require_exec() {
    if [ ! -x "$1" ]; then
        printf 'ERROR: missing executable %s\n' "$1" >&2
        exit 1
    fi
}

require_root
step "Checking both repositories are clean and committed"
refuse_dirty "$SESSION_REPO"
refuse_dirty "$UPDATE_REPO"

step "Checking the release binaries were built as kyle"
require_exec "$SESSION_REPO/target/release/gimbal-session"
require_exec "$SESSION_REPO/target/release/apt-gate"
require_file "$SESSION_REPO/data/compat.toml"
require_file "$SESSION_REPO/data/apt/95gimbal-session-gate"
require_file "$SESSION_REPO/data/apt/52gimbal-session-unattended"
require_file "$UPDATE_REPO/bin/gimbal"
require_file "$UPDATE_REPO/lib/mango-update"
require_file "$SESSION_REPO/canary/gimbal-session-canary"
require_file "$SESSION_REPO/canary/sudoers"

step "Validating the sudoers file with visudo before it is installed"
do_cmd visudo -cf "$SESSION_REPO/canary/sudoers"

step "Creating the install directories"
do_cmd install -d -m 0755 -o root -g root /usr/libexec/gimbal-session
do_cmd install -d -m 0755 -o root -g root /usr/share/gimbal-session
do_cmd install -d -m 0755 -o root -g root /etc/apt/apt.conf.d
do_cmd install -d -m 0755 -o root -g root /usr/local/lib/gimbal

step "Installing gimbal-session and the apt backstop"
do_cmd install -m 0755 -o root -g root \
    "$SESSION_REPO/target/release/gimbal-session" /usr/bin/gimbal-session
do_cmd install -m 0755 -o root -g root \
    "$SESSION_REPO/target/release/apt-gate" /usr/libexec/gimbal-session/apt-gate
do_cmd install -m 0644 -o root -g root \
    "$SESSION_REPO/data/compat.toml" /usr/share/gimbal-session/compat.toml

step "Installing the apt hook and the unattended-upgrades blacklist"
do_cmd install -m 0644 -o root -g root \
    "$SESSION_REPO/data/apt/95gimbal-session-gate" \
    /etc/apt/apt.conf.d/95gimbal-session-gate
do_cmd install -m 0644 -o root -g root \
    "$SESSION_REPO/data/apt/52gimbal-session-unattended" \
    /etc/apt/apt.conf.d/52gimbal-session-unattended

step "Backing up and installing the updated gimbal and mango-update"
if [ -e /usr/local/bin/gimbal ] && [ ! -e /usr/local/bin/gimbal.pre-s4 ]; then
    do_cmd install -m 0755 -o root -g root /usr/local/bin/gimbal /usr/local/bin/gimbal.pre-s4
fi
if [ -e /usr/local/lib/gimbal/mango-update ] &&
    [ ! -e /usr/local/lib/gimbal/mango-update.pre-s4 ]; then
    do_cmd install -m 0755 -o root -g root \
        /usr/local/lib/gimbal/mango-update /usr/local/lib/gimbal/mango-update.pre-s4
fi
do_cmd install -m 0755 -o root -g root "$UPDATE_REPO/bin/gimbal" /usr/local/bin/gimbal
do_cmd install -m 0755 -o root -g root \
    "$UPDATE_REPO/lib/mango-update" /usr/local/lib/gimbal/mango-update

step "Installing the canary script and its sudoers rule"
do_cmd install -m 0755 -o root -g root \
    "$SESSION_REPO/canary/gimbal-session-canary" \
    /usr/local/sbin/gimbal-session-canary
do_cmd install -m 0440 -o root -g root \
    "$SESSION_REPO/canary/sudoers" /etc/sudoers.d/gimbal-session-canary

step "Verifying sudoers after the install"
do_cmd visudo -c

if [ "$DRY" = 1 ]; then
    printf '\nDry run complete; nothing was changed.\n'
    exit 0
fi

step "Installed file checksums (installed vs repository)"
for pair in \
    "/usr/bin/gimbal-session:$SESSION_REPO/target/release/gimbal-session" \
    "/usr/libexec/gimbal-session/apt-gate:$SESSION_REPO/target/release/apt-gate" \
    "/usr/share/gimbal-session/compat.toml:$SESSION_REPO/data/compat.toml" \
    "/etc/apt/apt.conf.d/95gimbal-session-gate:$SESSION_REPO/data/apt/95gimbal-session-gate" \
    "/etc/apt/apt.conf.d/52gimbal-session-unattended:$SESSION_REPO/data/apt/52gimbal-session-unattended" \
    "/usr/local/bin/gimbal:$UPDATE_REPO/bin/gimbal" \
    "/usr/local/lib/gimbal/mango-update:$UPDATE_REPO/lib/mango-update" \
    "/usr/local/sbin/gimbal-session-canary:$SESSION_REPO/canary/gimbal-session-canary"; do
    installed="${pair%%:*}"
    repository="${pair#*:}"
    printf '  %s  %s\n' "$(sha256sum "$installed" | cut -d' ' -f1)" "$installed"
    printf '  %s  %s (repo)\n' "$(sha256sum "$repository" | cut -d' ' -f1)" "$repository"
done

printf '\nS4 is installed. The units, session entry and portal drop-ins are S5.\n'
printf 'Roll back with: sudo %s/s4-uninstall.sh\n' "$SCRIPT_DIR"
