#!/bin/bash
# S5 install: the systemd user units, their drop-ins, the "Gimbal" session
# entry, and the S5 gimbal-session binary (which adds start.log). Kyle runs
# this with sudo.
#
#   sudo ./install/s5-install.sh            install
#   sudo ./install/s5-install.sh --dry-run  print only, change nothing
#
# The file list is install/s5-files.txt; the uninstall reads the same list.
# Units go to /usr/lib/systemd/user (dirs 0755, files 0644, root:root); the
# session entry goes to /usr/share/wayland-sessions/gimbal.desktop (0644).
#
# It never runs systemctl, daemon-reload or loginctl, and never touches
# /etc/greetd, /etc/pam.d, ~/.config, /usr/bin/mango or mango.desktop.
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
SESSION_REPO="$(cd "$SCRIPT_DIR/.." && pwd)"
FILE_LIST="$SCRIPT_DIR/s5-files.txt"
BINARY_SHA_FILE="$SCRIPT_DIR/s5-binary.sha256"
UNITS_DEST="/usr/lib/systemd/user"
SESSIONS_DEST="/usr/share/wayland-sessions"
RELEASE_BIN="$SESSION_REPO/target/release/gimbal-session"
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
    local changes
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
}

require_file() {
    if [ ! -f "$1" ]; then
        printf 'ERROR: missing %s\n' "$1" >&2
        exit 1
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

require_root
step "Checking the repository is clean and committed"
refuse_dirty "$SESSION_REPO"

step "Checking the S5 file list"
require_file "$FILE_LIST"
mapfile -t listed_files < <(read_list)
if [ "${#listed_files[@]}" -eq 0 ]; then
    printf 'ERROR: %s lists no files\n' "$FILE_LIST" >&2
    exit 1
fi
for file in "${listed_files[@]}"; do
    require_file "$SESSION_REPO/$file"
    if ! dest_for "$file" >/dev/null; then
        printf 'ERROR: %s has no install destination for %s\n' "$FILE_LIST" "$file" >&2
        exit 1
    fi
done

actual_units="$(find "$SESSION_REPO/units" -type f -printf '%P\n' | sort)"
listed_units="$(printf '%s\n' "${listed_files[@]}" | sed -n 's|^units/||p' | sort)"
if [ "$actual_units" != "$listed_units" ]; then
    printf 'ERROR: units/ and %s disagree\n' "$FILE_LIST" >&2
    printf 'Only in units/:\n' >&2
    comm -23 <(printf '%s\n' "$actual_units") <(printf '%s\n' "$listed_units") >&2 || true
    printf 'Only in the list:\n' >&2
    comm -13 <(printf '%s\n' "$actual_units") <(printf '%s\n' "$listed_units") >&2 || true
    exit 1
fi
printf '    %d files, %d unit files\n' "${#listed_files[@]}" "$(printf '%s\n' "$listed_units" | wc -l)"

step "Checking the existing Mango entry stays untouched"
require_file "$SESSIONS_DEST/mango.desktop"
printf '    %s stays untouched\n' "$SESSIONS_DEST/mango.desktop"

step "Checking the release binary is current and installing it"
require_file "$RELEASE_BIN"
require_file "$INSTALLED_BIN"
require_file "$BINARY_SHA_FILE"
expected_sha="$(sed -n '1p' "$BINARY_SHA_FILE" | tr -d '[:space:]')"
if [[ ! "$expected_sha" =~ ^[0-9a-f]{64}$ ]]; then
    printf 'ERROR: %s does not contain one sha256 hash\n' "$BINARY_SHA_FILE" >&2
    exit 1
fi
newer="$(find "$SESSION_REPO/src" "$SESSION_REPO/Cargo.lock" \
    -newer "$RELEASE_BIN" -print -quit)"
if [ -n "$newer" ]; then
    printf 'ERROR: %s is older than %s\n' "$RELEASE_BIN" "$newer" >&2
    printf 'Build it first: (cd %q && /usr/bin/cargo build --release)\n' "$SESSION_REPO" >&2
    exit 1
fi
old_sha="$(sha256sum "$INSTALLED_BIN" | cut -d' ' -f1)"
new_sha="$(sha256sum "$RELEASE_BIN" | cut -d' ' -f1)"
printf '    old %s: %s\n' "$INSTALLED_BIN" "$old_sha"
printf '    new %s: %s\n' "$RELEASE_BIN" "$new_sha"
printf '    pinned %s: %s\n' "$BINARY_SHA_FILE" "$expected_sha"
if [ "$new_sha" != "$expected_sha" ]; then
    printf 'ERROR: the release binary is not the reviewed build\n' >&2
    printf '  release: %s\n' "$new_sha" >&2
    printf '  pinned:  %s\n' "$expected_sha" >&2
    printf 'Rebuild from this commit with: (cd %q && /usr/bin/cargo build --release)\n' \
        "$SESSION_REPO" >&2
    exit 1
fi
if [ -e "$BACKUP_BIN" ]; then
    printf '    keeping existing %s\n' "$BACKUP_BIN"
else
    do_cmd install -m 0755 -o root -g root "$INSTALLED_BIN" "$BACKUP_BIN"
fi
do_cmd install -m 0755 -o root -g root "$RELEASE_BIN" "$INSTALLED_BIN"

step "Creating the install directories"
do_cmd install -d -m 0755 -o root -g root "$UNITS_DEST"
do_cmd install -d -m 0755 -o root -g root "$SESSIONS_DEST"
mapfile -t unit_dirs < <(printf '%s\n' "${listed_files[@]}" |
    sed -n 's|^units/\(.*\)/[^/]*$|\1|p' | sort -u)
for dir in "${unit_dirs[@]}"; do
    do_cmd install -d -m 0755 -o root -g root "$UNITS_DEST/$dir"
done

step "Installing the files from s5-files.txt"
for file in "${listed_files[@]}"; do
    dest="$(dest_for "$file")"
    do_cmd install -m 0644 -o root -g root "$SESSION_REPO/$file" "$dest"
done

if [ "$DRY" = 1 ]; then
    printf '\nDry run complete; nothing was changed.\n'
    exit 0
fi

step "Installed file checksums (installed vs repository)"
while IFS= read -r file; do
    dest="$(dest_for "$file")"
    printf '  %s  %s\n' "$(sha256sum "$dest" | cut -d' ' -f1)" "$dest"
    printf '  %s  %s (repo)\n' "$(sha256sum "$SESSION_REPO/$file" | cut -d' ' -f1)" "$SESSION_REPO/$file"
done < <(read_list)

printf '\nS5 is installed. Reboot before the first login:\n'
printf '  the user manager runs from boot (Linger=yes), so a reboot loads the\n'
printf '  new units without a daemon-reload on the live session.\n'
printf 'Then log in with "Mango" first, run tools/login-check, and only then try "Gimbal".\n'
printf 'Roll back with: sudo %s/s5-uninstall.sh\n' "$SCRIPT_DIR"
