#!/bin/bash
# Unit tests for tools/login-check's entry classifier. It sources the script
# (the main body only runs when the script is executed) and feeds it the four
# cgroup shapes the host can produce.
set -euo pipefail

HERE="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
# shellcheck disable=SC1091
source "$HERE/../tools/login-check"

failures=0

check() {
    local expected="$1" cgroup="$2" fallback="$3" pid="$4" actual
    actual="$(classify_entry "$cgroup" "$fallback" "$pid")"
    if [ "$actual" != "$expected" ]; then
        printf 'FAIL: cgroup=%s fallback=%s pid=%s: expected %s, got %s\n' \
            "$cgroup" "$fallback" "$pid" "$expected" "$actual" >&2
        failures=$((failures + 1))
    fi
}

check gimbal \
    "/user.slice/user-1000.slice/user@1000.service/session-graphical.slice/gimbal-mango.service" \
    0 1234
check gimbal \
    "/user.slice/user-1000.slice/user@1000.service/session-graphical.slice/gimbal-mango.service" \
    2 1234
check plain "/user.slice/user-1000.slice/session-7.scope" 0 1234
check fallback "/user.slice/user-1000.slice/session-7.scope" 1 1234
check none "" 0 ""
check unknown "/user.slice/user-1000.slice/user@1000.service/app.slice/foo.service" 0 1234

if [ "$failures" -ne 0 ]; then
    printf '%d login-check classifier test(s) failed\n' "$failures" >&2
    exit 1
fi
printf 'login-check: 6 classifier tests passed\n'
