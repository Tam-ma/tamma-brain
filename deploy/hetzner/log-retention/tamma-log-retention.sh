#!/bin/bash
# Daily: delete or empty log data older than TAMMA_LOG_MAX_DAYS (default 30).
# See docs/HETZNER-DEPLOYMENT.md, "Log retention (30 days)".
#
# * Container logs are judged by the timestamp of their FIRST (oldest) line,
#   not by mtime (which is the newest line):
#   - a rotated file (*-json.log.N, CRI *.log.<time>[.gz]) is deleted;
#   - the active file is EMPTIED (truncate -s 0). Docker json-file, containerd
#     (CRI) and k3s write these files with O_APPEND, so the next write lands
#     at offset 0 and nothing is corrupted. Trimming only the old lines would
#     mean rewriting a file that is being appended to, which races with the
#     writer.
#   Both can drop recent lines of a quiet container; neither keeps old ones.
# * Old rsyslog files (syslog*, auth.log*, ...) go when their mtime is more
#   than MAX_DAYS days old (find -mtime). Recent ones are kept.
# * Any other file under /var/log not written for MAX_DAYS days is deleted.
set -uo pipefail
MAX_DAYS="${TAMMA_LOG_MAX_DAYS:-30}"
MAX_MIN=$((MAX_DAYS * 1440))
CUTOFF=$(($(date +%s) - MAX_DAYS * 86400))

# first_ts FORMAT FILE: print the first line's timestamp, or nothing.
#   docker: {"log":"...","stream":"stdout","time":"<RFC3339Nano>"}  (time is
#           the last key; anchoring at the end ignores timestamps in "log")
#   cri:    <RFC3339Nano> stdout|stderr F|P <message>
#   logrus: time="<RFC3339>" level=... (k3s containerd.log)
first_ts() {
  local line
  # zcat -f also reads uncompressed files. 1 MiB covers Docker's and CRI's
  # 16 KiB line limit, even after JSON escaping.
  line=$(zcat -f -- "$2" 2>/dev/null | head -c 1048576 | head -n 1)
  case "$1" in
    docker) sed -nE 's/.*"time":"([^"]+)"\}[[:space:]]*$/\1/p' <<<"$line" ;;
    cri) sed -nE 's/^([0-9]{4}-[0-9]{2}-[0-9]{2}T[^ ]+) (stdout|stderr) .*/\1/p' <<<"$line" ;;
    logrus) sed -nE 's/^time="([^"]+)".*/\1/p' <<<"$line" ;;
  esac
}

# is_old FORMAT FILE: true if the file's first line is older than the limit.
# Without a readable timestamp, fall back to the mtime (newest line): a file
# not written for MAX_DAYS is all old.
is_old() {
  local ts secs
  ts=$(first_ts "$1" "$2")
  if [ -z "$ts" ] || ! secs=$(date -d "$ts" +%s 2>/dev/null); then
    secs=$(stat -c %Y -- "$2" 2>/dev/null) || return 1
  fi
  [ "$secs" -lt "$CUTOFF" ]
}

# container_logs FORMAT DIR ACTIVE_NAME ROTATED_NAME: delete each rotated file
# and empty each active file whose first line is older than the limit.
container_logs() {
  local f
  [ -d "$2" ] || return 0
  while IFS= read -r -d '' f; do
    if is_old "$1" "$f"; then
      rm -f -- "$f" && echo "deleted $f"
    fi
  done < <(find "$2" -xdev -type f -name "$4" -print0)
  while IFS= read -r -d '' f; do
    if [ -s "$f" ] && is_old "$1" "$f"; then
      truncate -s 0 -- "$f" && echo "emptied $f"
    fi
  done < <(find "$2" -xdev -type f -name "$3" -print0)
}

# Kubernetes container logs (kubelet/containerd CRI format, k3s nodes).
container_logs cri /var/log/pods '*.log' '*.log.*'
# Docker json-file container logs (Docker Compose host).
container_logs docker /var/lib/docker/containers '*-json.log' '*-json.log.*'
# k3s' embedded containerd log (k3s never rotates it).
f=/var/lib/rancher/k3s/agent/containerd/containerd.log
if [ -s "$f" ] && is_old logrus "$f"; then
  truncate -s 0 -- "$f" && echo "emptied $f"
fi
# journald (also bounded by journald.conf.d/50-tamma-retention.conf).
if command -v journalctl >/dev/null 2>&1; then
  journalctl --rotate >/dev/null 2>&1
  journalctl --vacuum-time="${MAX_DAYS}d" >/dev/null 2>&1 || echo "journal vacuum failed"
fi
# rsyslog output (rsyslog is off, so these files no longer change): same rule
# as install.sh. auth.log younger than the limit is kept for forensics.
find /var/log -maxdepth 1 -type f \
  \( -name 'syslog*' -o -name 'auth.log*' -o -name 'kern.log*' -o -name 'mail.log*' \
     -o -name 'mail.err*' -o -name 'user.log*' -o -name 'cron.log*' \) \
  -mtime +"$MAX_DAYS" -print -delete | sed 's/^/deleted /'
# Everything else under /var/log (rotated files, and plain files such as
# cloud-init-output.log that nothing rotates): deleted once not written for
# MAX_DAYS days. The login databases are bounded separately (logrotate for
# wtmp/btmp, lastlog emptied below), and deleting them would break login
# accounting.
find /var/log -xdev \( -path /var/log/pods -o -path /var/log/journal \) -prune -o -type f \
  ! -name wtmp ! -name btmp ! -name lastlog ! -name faillog -mmin +"$MAX_MIN" \
  -print -exec rm -f -- {} + | sed 's/^/deleted /'
# lastlog keeps each account's last login source address forever.
if [ -s /var/log/lastlog ]; then
  : >/var/log/lastlog
fi
exit 0
