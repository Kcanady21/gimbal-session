#!/bin/bash
# Remove exactly what S5 installed: the files in install/s5-files.txt, plus
# the S5 gimbal-session binary (restored from /usr/bin/gimbal-session.pre-s5
# when that backup exists). Kyle runs this with sudo, including from a TTY
# when a Gimbal login has failed.
#
#   sudo ./install/s5-uninstall.sh
#   sudo ./install/s5-uninstall.sh --dry-run
#
# It deliberately does not refuse a dirty repository, and it works from any
# directory and without git on PATH. It leaves the S4 install alone;
# s4-uninstall.sh owns that. It never touches mango.desktop, /usr/bin/mango,
# /etc/greetd, /etc/pam.d or ~/.config.
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
SESSION_REPO="$(cd "$SCRIPT_DIR/.." && pwd)"
FILE_LIST="$SCRIPT_DIR/s5-files.txt"
UNITS_DEST="/usr/lib/systemd/user"
SESSIONS_DEST="/usr/share/wayland-sessions"
INSTALLED_BIN="/usr/bin/gimbal-session"
BACKUP_BIN="/usr/bin/gimbal-session.pre-s5"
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

read_list() {
    sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' \
        -e '/^#/d' -e '/^$/d' "$FILE_LIST"
}

dest_for() {
    case "$1" in
        units/*) printf '%s/%s' "$UNITS_DEST" "${1#units/}" ;;
        data/wayland-sessions/gimbal.desktop) printf '%s/gimbal.desktop' "$SESSIONS_DEST" ;;
        *) return 1 ;;
    esac
}

if [ "$DRY" = 0 ] && [ "$(id -u)" -ne 0 ]; then
    printf 'ERROR: run this with sudo\n' >&2
    exit 1
fi
if [ ! -f "$FILE_LIST" ]; then
    printf 'ERROR: missing %s\n' "$FILE_LIST" >&2
    exit 1
fi

step "Recording the repository HEAD"
if command -v git >/dev/null 2>&1 &&
    git -C "$SESSION_REPO" rev-parse --git-dir >/dev/null 2>&1; then
    printf '    %s at %s\n' "$SESSION_REPO" "$(git -C "$SESSION_REPO" rev-parse --short HEAD)"
else
    printf '    git is not available (or %s is not a repository); skipping HEAD\n' "$SESSION_REPO"
fi

step "Restoring the pre-S5 gimbal-session, when backed up"
if [ -e "$BACKUP_BIN" ]; then
    do_cmd install -m 0755 -o root -g root "$BACKUP_BIN" "$INSTALLED_BIN"
    do_cmd rm -f "$BACKUP_BIN"
else
    printf '    no %s; leaving the installed gimbal-session\n' "$BACKUP_BIN"
fi

step "Removing the S5 files from s5-files.txt"
while IFS= read -r file; do
    if ! dest="$(dest_for "$file")"; then
        printf 'ERROR: %s has no uninstall destination for %s\n' "$FILE_LIST" "$file" >&2
        exit 1
    fi
    do_cmd rm -f "$dest"
done < <(read_list)

step "Removing now-empty S5 unit directories"
mapfile -t unit_dirs < <(read_list |
    sed -n 's|^units/\(.*\)/[^/]*$|\1|p' | sort -u)
for dir in "${unit_dirs[@]}"; do
    do_cmd rmdir --ignore-fail-on-non-empty "$UNITS_DEST/$dir"
done

if [ "$DRY" = 1 ]; then
    printf '\nDry run complete; nothing was changed.\n'
    exit 0
fi

printf '\nS5 is removed. The S4 install and mango.desktop were not touched.\n'
printf 'Reboot before the next login, so the user manager drops the removed units.\n'
printf 'Then "Mango" is the only session entry again.\n'
printf 'Remove S4 as well with: sudo %s/s4-uninstall.sh\n' "$SCRIPT_DIR"
