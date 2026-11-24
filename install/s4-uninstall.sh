#!/bin/bash
# Remove what S4 installed and restore the pre-S4 gimbal/mango-update when a
# backup exists. Kyle runs this with sudo.
#
#   sudo ./install/s4-uninstall.sh            uninstall
#   sudo ./install/s4-uninstall.sh --dry-run  print only, change nothing
#
# It never removes /var/lib/gimbal-session: the run records are evidence.
set -euo pipefail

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

if [ "$DRY" = 0 ] && [ "$(id -u)" -ne 0 ]; then
    printf 'ERROR: run this with sudo\n' >&2
    exit 1
fi

step "Removing the S4 apt hook and blacklist"
do_cmd rm -f /etc/apt/apt.conf.d/95gimbal-session-gate
do_cmd rm -f /etc/apt/apt.conf.d/52gimbal-session-unattended

step "Removing gimbal-session, the apt backstop and the manifest"
do_cmd rm -f /usr/bin/gimbal-session
do_cmd rm -f /usr/libexec/gimbal-session/apt-gate
do_cmd rm -f /usr/share/gimbal-session/compat.toml

step "Restoring the pre-S4 gimbal and mango-update, when backed up"
if [ -e /usr/local/bin/gimbal.pre-s4 ]; then
    do_cmd install -m 0755 -o root -g root /usr/local/bin/gimbal.pre-s4 /usr/local/bin/gimbal
    do_cmd rm -f /usr/local/bin/gimbal.pre-s4
else
    printf '    no /usr/local/bin/gimbal.pre-s4; leaving the installed gimbal\n'
fi
if [ -e /usr/local/lib/gimbal/mango-update.pre-s4 ]; then
    do_cmd install -m 0755 -o root -g root \
        /usr/local/lib/gimbal/mango-update.pre-s4 /usr/local/lib/gimbal/mango-update
    do_cmd rm -f /usr/local/lib/gimbal/mango-update.pre-s4
else
    printf '    no mango-update.pre-s4; leaving the installed mango-update\n'
fi

step "Removing the canary script and its sudoers rule"
do_cmd rm -f /etc/sudoers.d/gimbal-session-canary
do_cmd rm -f /usr/local/sbin/gimbal-session-canary

step "Checking sudoers after the removal"
do_cmd visudo -c

step "Removing now-empty install directories (never /var/lib/gimbal-session)"
do_cmd rmdir --ignore-fail-on-non-empty /usr/libexec/gimbal-session
do_cmd rmdir --ignore-fail-on-non-empty /usr/share/gimbal-session

if [ "$DRY" = 1 ]; then
    printf '\nDry run complete; nothing was changed.\n'
    exit 0
fi
printf '\nS4 is uninstalled. Run records in /var/lib/gimbal-session were kept.\n'
