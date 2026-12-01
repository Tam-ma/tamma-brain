#!/bin/bash
# Daily: delete or empty log data older than TAMMA_LOG_MAX_DAYS (default 30).
# Rotated files go when their mtime (= newest line) passes the limit. Active
# files are emptied when their FIRST line passes it; their writers use
# O_APPEND, so truncating in place is safe. See docs/HETZNER-DEPLOYMENT.md.
set -uo pipefail
MAX_DAYS="${TAMMA_LOG_MAX_DAYS:-30}"
MAX_MIN=$((MAX_DAYS * 1440))
CUTOFF=$(($(date +%s) - MAX_DAYS * 86400))
TS='[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:?[0-9]{2})'

# Empty each active file whose first line is older than the limit.
empty_stale() {
  local f ts
  for f in "$@"; do
    [ -s "$f" ] || continue
    ts=$(head -c 8192 -- "$f" 2>/dev/null | head -n 1 | grep -oE "$TS" | head -n 1)
    [ -n "$ts" ] || continue
    ts=$(date -d "$ts" +%s 2>/dev/null) || continue
    [ "$ts" -lt "$CUTOFF" ] && truncate -s 0 -- "$f" && echo "emptied $f"
  done
}

# Delete files under $1 named like $2 that are older than the limit.
delete_old() {
  [ -d "$1" ] && find "$1" -xdev -type f -name "$2" -mmin +"$MAX_MIN" -print -delete \
    | sed 's/^/deleted /'
}

# Kubernetes container logs (kubelet/containerd on k3s nodes).
delete_old /var/log/pods '*.log.*'
mapfile -t f < <(find /var/log/pods -xdev -type f -name '*.log' 2>/dev/null)
empty_stale "${f[@]}"
# Docker json-file container logs (Docker Compose host).
delete_old /var/lib/docker/containers '*-json.log.*'
mapfile -t f < <(find /var/lib/docker/containers -xdev -type f -name '*-json.log' 2>/dev/null)
empty_stale "${f[@]}"
# k3s' embedded containerd log (k3s never rotates it).
empty_stale /var/lib/rancher/k3s/agent/containerd/containerd.log
# journald (also bounded by journald.conf.d/50-tamma-retention.conf).
journalctl --rotate >/dev/null 2>&1
journalctl --vacuum-time="${MAX_DAYS}d" >/dev/null 2>&1 || echo "journal vacuum failed"
# Rotated classic logs anywhere else in /var/log.
find /var/log -xdev \( -path /var/log/pods -o -path /var/log/journal \) -prune -o -type f \
  \( -name '*.[0-9]' -o -name '*.gz' -o -name '*.old' \) -mmin +"$MAX_MIN" \
  -print -exec rm -f -- {} + | sed 's/^/deleted /'
# lastlog keeps each account's last login source address forever.
[ -s /var/log/lastlog ] && : > /var/log/lastlog
exit 0
