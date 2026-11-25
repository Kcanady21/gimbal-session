#!/bin/bash
# Unit tests for tools/login-check's entry classifier and session-id chooser.
# It sources the script (the main body only runs when the script is executed)
# and feeds it the cgroup shapes and logind lists the host can produce.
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

check_pick() {
    local expected="$1" env_id="$2" mango_id="$3" candidates="$4" actual
    actual="$(select_session_id "$env_id" "$mango_id" "$candidates")"
    if [ "$actual" != "$expected" ]; then
        printf 'FAIL: env=%s mango=%s candidates=%q: expected %q, got %q\n' \
            "$env_id" "$mango_id" "$candidates" "$expected" "$actual" >&2
        failures=$((failures + 1))
    fi
}

# The real cgroup: session-graphical.slice sits inside session.slice.
check gimbal \
    "/user.slice/user-1000.slice/user@1000.service/session.slice/session-graphical.slice/gimbal-mango.service" \
    0 1234
check gimbal \
    "/user.slice/user-1000.slice/user@1000.service/session.slice/session-graphical.slice/gimbal-mango.service" \
    2 1234
check plain "/user.slice/user-1000.slice/session-7.scope" 0 1234
check fallback "/user.slice/user-1000.slice/session-7.scope" 1 1234
check none "" 0 ""
check unknown "/user.slice/user-1000.slice/user@1000.service/session.slice/app.slice/foo.service" 0 1234
# The shape the fixtures used before L2 (no session.slice); a real host never
# produces it, so it must not classify as Gimbal.
check unknown "/user.slice/user-1000.slice/user@1000.service/session-graphical.slice/gimbal-mango.service" 0 1234

# XDG_SESSION_ID from the environment wins.
check_pick $'4\tenvironment' 4 7 $'8 seat0 user yes'
# A Ghostty shell has none; Mango's environ does.
check_pick $'7\tMango environ' "" 7 $'8 seat0 user yes'
# Nothing in either environment: the active seat0 user session.
check_pick $'8\tloginctl seat0 session' "" "" $'4 seat0 user no\n7 seat1 user yes\n8 seat0 user yes'
# Nothing at all.
check_pick $'\tnone' "" "" ""

if [ "$failures" -ne 0 ]; then
    printf '%d login-check test(s) failed\n' "$failures" >&2
    exit 1
fi
printf 'login-check: 12 tests passed\n'