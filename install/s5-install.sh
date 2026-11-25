#!/bin/bash
# S5 install: the systemd user units, their drop-ins, and the "Gimbal" session
# entry. Kyle runs this with sudo.
#
#   sudo ./install/s5-install.sh            install
#   sudo ./install/s5-install.sh --dry-run  print only, change nothing
#
# It installs every file under units/ into /usr/lib/systemd/user, keeping the
# drop-in directories, and data/wayland-sessions/gimbal.desktop into
# /usr/share/wayland-sessions.
#
# It never runs systemctl, daemon-reload or loginctl, and never touches
# /etc/greetd, /etc/pam.d, ~/.config, /usr/bin/mango or mango.desktop. The S4
# pieces (gimbal-session, apt-gate, the hook, gimbal, mango-update, the canary)
# stay s4-install.sh's job.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
SESSION_REPO="$(cd "$SCRIPT_DIR/.." && pwd)"
UNITS_DEST="/usr/lib/systemd/user"
SESSIONS_DEST="/usr/share/wayland-sessions"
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

require_root
step "Checking the repository is clean and committed"
refuse_dirty "$SESSION_REPO"

step "Checking /usr/bin/gimbal-session is the release build"
require_file "$SESSION_REPO/target/release/gimbal-session"
require_file /usr/bin/gimbal-session
repo_sha="$(sha256sum "$SESSION_REPO/target/release/gimbal-session" | cut -d' ' -f1)"
installed_sha="$(sha256sum /usr/bin/gimbal-session | cut -d' ' -f1)"
if [ "$repo_sha" != "$installed_sha" ]; then
    printf 'ERROR: /usr/bin/gimbal-session differs from the release build\n' >&2
    printf '  installed: %s\n' "$installed_sha" >&2
    printf '  release:   %s\n' "$repo_sha" >&2
    printf 'Part A changes no Rust code, so this script will not replace the binary.\n' >&2
    printf 'Install the S4 release first: sudo %s/s4-install.sh\n' "$SCRIPT_DIR" >&2
    exit 1
fi
printf '    sha256 %s\n' "$repo_sha"

step "Checking the existing Mango entry and the Gimbal entry source"
require_file "$SESSIONS_DEST/mango.desktop"
require_file "$SESSION_REPO/data/wayland-sessions/gimbal.desktop"
printf '    %s stays untouched\n' "$SESSIONS_DEST/mango.desktop"

step "Creating the install directories"
do_cmd install -d -m 0755 -o root -g root "$UNITS_DEST"
do_cmd install -d -m 0755 -o root -g root "$SESSIONS_DEST"

step "Installing the user units and their drop-in directories"
mapfile -t unit_dirs < <(find "$SESSION_REPO/units" -mindepth 1 -type d -printf '%P\n' | sort)
for dir in "${unit_dirs[@]}"; do
    do_cmd install -d -m 0755 -o root -g root "$UNITS_DEST/$dir"
done

mapfile -t unit_files < <(find "$SESSION_REPO/units" -type f -printf '%P\n' | sort)
if [ "${#unit_files[@]}" -eq 0 ]; then
    printf 'ERROR: no files found under %s/units\n' "$SESSION_REPO" >&2
    exit 1
fi
for file in "${unit_files[@]}"; do
    do_cmd install -m 0644 -o root -g root "$SESSION_REPO/units/$file" "$UNITS_DEST/$file"
done

step "Installing the Gimbal session entry next to Mango"
do_cmd install -m 0644 -o root -g root \
    "$SESSION_REPO/data/wayland-sessions/gimbal.desktop" \
    "$SESSIONS_DEST/gimbal.desktop"

if [ "$DRY" = 1 ]; then
    printf '\nDry run complete; nothing was changed.\n'
    exit 0
fi

step "Installed file checksums (installed vs repository)"
while IFS= read -r file; do
    installed="$UNITS_DEST/$file"
    repository="$SESSION_REPO/units/$file"
    printf '  %s  %s\n' "$(sha256sum "$installed" | cut -d' ' -f1)" "$installed"
    printf '  %s  %s (repo)\n' "$(sha256sum "$repository" | cut -d' ' -f1)" "$repository"
done < <(find "$SESSION_REPO/units" -type f -printf '%P\n' | sort)
printf '  %s  %s\n' \
    "$(sha256sum "$SESSIONS_DEST/gimbal.desktop" | cut -d' ' -f1)" \
    "$SESSIONS_DEST/gimbal.desktop"
printf '  %s  %s (repo)\n' \
    "$(sha256sum "$SESSION_REPO/data/wayland-sessions/gimbal.desktop" | cut -d' ' -f1)" \
    "$SESSION_REPO/data/wayland-sessions/gimbal.desktop"

printf '\nS5 session files are installed. Reboot before the first login:\n'
printf '  the user manager runs from boot (Linger=yes), so a reboot loads the\n'
printf '  new units without a daemon-reload on the live session.\n'
printf 'Then log in with "Mango" first, run tools/login-check, and only then try "Gimbal".\n'
printf 'Roll back with: sudo %s/s5-uninstall.sh\n' "$SCRIPT_DIR"
