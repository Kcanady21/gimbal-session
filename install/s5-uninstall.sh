#!/bin/bash
# Remove exactly what S5 installed: the user units, their drop-ins and the
# "Gimbal" session entry. Kyle runs this with sudo.
#
#   sudo ./install/s5-uninstall.sh            uninstall
#   sudo ./install/s5-uninstall.sh --dry-run  print only, change nothing
#
# It leaves the S4 install alone; s4-uninstall.sh owns that. It never touches
# mango.desktop, /usr/bin/mango, /etc/greetd, /etc/pam.d or ~/.config.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
SESSION_REPO="$(cd "$SCRIPT_DIR/.." && pwd)"
UNITS_DEST="/usr/lib/systemd/user"
SESSIONS_DEST="/usr/share/wayland-sessions"
DRY=0

readonly -a UNIT_FILES=(
    app-graphical.slice
    background-graphical.slice
    gimbal-session-pre.target
    gimbal-session.target
    session-graphical.slice
    session.slice.d/50-gimbal-session.conf
    protonplus.service.d/50-gimbal-session.conf
    xdg-desktop-portal.service.d/50-gimbal-session.conf
    xdg-desktop-portal-gtk.service.d/50-gimbal-session.conf
)

readonly -a UNIT_DIRS=(
    session.slice.d
    protonplus.service.d
    xdg-desktop-portal.service.d
    xdg-desktop-portal-gtk.service.d
)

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

if [ "$DRY" = 0 ] && [ "$(id -u)" -ne 0 ]; then
    printf 'ERROR: run this with sudo\n' >&2
    exit 1
fi

step "Checking the repository is clean and committed"
if ! git -C "$SESSION_REPO" rev-parse --git-dir >/dev/null 2>&1; then
    printf 'ERROR: %s is not a git repository\n' "$SESSION_REPO" >&2
    exit 1
fi
changes="$(git -C "$SESSION_REPO" status --porcelain --untracked-files=no)"
if [ -n "$changes" ]; then
    printf 'ERROR: %s has uncommitted changes:\n%s\n' "$SESSION_REPO" "$changes" >&2
    exit 1
fi
printf '    %s at %s\n' "$SESSION_REPO" "$(git -C "$SESSION_REPO" rev-parse --short HEAD)"

step "Removing the S5 user units and drop-ins (fixed list)"
for file in "${UNIT_FILES[@]}"; do
    do_cmd rm -f "$UNITS_DEST/$file"
done

step "Removing the Gimbal session entry"
do_cmd rm -f "$SESSIONS_DEST/gimbal.desktop"

step "Removing now-empty S5 drop-in directories"
for dir in "${UNIT_DIRS[@]}"; do
    do_cmd rmdir --ignore-fail-on-non-empty "$UNITS_DEST/$dir"
done

if [ "$DRY" = 1 ]; then
    printf '\nDry run complete; nothing was changed.\n'
    exit 0
fi

printf '\nS5 session files are removed. The S4 install and mango.desktop were not touched.\n'
printf 'Reboot before the next login, so the user manager drops the removed units.\n'
printf 'Then "Mango" is the only session entry again.\n'
printf 'Remove S4 as well with: sudo %s/s4-uninstall.sh\n' "$SCRIPT_DIR"
