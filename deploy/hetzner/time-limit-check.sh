#!/usr/bin/env bash
# Says which `timeout` a host has, and that a command stopped by it lets go of its lock.
# GNU's (Ubuntu 24.04) kills the command's whole group, uutils' (26.04) the command only.
# The command is built like the deploy's report: the lock holder ignores SIGTERM and what
# runs under it does not inherit the lock. Touches one temporary file, takes 2 to 3 s,
# prints one line of fixed words and always exits 0.
set -u
kind=other
case "$(timeout --version 2>/dev/null | head -n 1)" in
  *uutils*) kind=uutils ;;
  *GNU*) kind=gnu ;;
esac
released=unknown
if f="$(mktemp 2>/dev/null)"; then
  trap 'rm -f "$f"' EXIT
  timeout --kill-after=1s 1s bash -c \
    'exec 9>"$1" && flock -n 9 || exit 75; trap "" TERM; echo locked >"$1"; sleep 5 9>&-; exit 0' \
    _ "$f" </dev/null >/dev/null 2>&1
  rc=$?
  if [ "$rc" -ne 0 ] && [ "$(cat "$f" 2>/dev/null)" = locked ]; then
    if flock -n "$f" true; then released=yes; else released=no; fi
  fi
fi
echo "time limit on the host: $kind, lock let go: $released"
exit 0
