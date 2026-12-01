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
#   than MAX_DAYS days old (find -mtime). In the others, lines older than the
#   limit are dropped and recent lines kept.
# * lastlog: entries older than the limit are cleared; recent ones are kept.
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

# trim_rsyslog FILE: drop the lines older than the limit from an rsyslog file
# that is no longer written (gzip or plain). Ubuntu 24.04's rsyslog starts each
# line with an RFC 3339 timestamp. Lines are in time order, so everything from
# the first recent line on is kept. The file is left whole (to the mtime rule)
# when its first line has no such timestamp (traditional format), when a line
# carries a different UTC offset than the first (a DST change would shift the
# cutoff), or when no line would be kept (the timestamps cannot be trusted for
# a file the mtime rule kept). Owner, mode and mtime are preserved.
trim_rsyslog() {
  local f="$1" first ts secs off offs cut tmp
  first=$(zcat -f -- "$f" 2>/dev/null | head -c 65536 | head -n 1)
  ts=$(sed -nE 's/^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:[0-9]{2})) .*/\1/p' <<<"$first")
  [ -n "$ts" ] || return 0
  secs=$(date -d "$ts" +%s 2>/dev/null) || return 0
  [ "$secs" -lt "$CUTOFF" ] || return 0
  # The cutoff as text in the file's UTC offset, comparable with the first 19
  # characters of each line. Every timestamped line must carry that offset.
  offs=0
  off=Z
  case "$ts" in
    *[+-][0-9][0-9]:[0-9][0-9])
      off=${ts: -6}
      offs=$((10#${off:1:2} * 3600 + 10#${off:4:2} * 60))
      [ "${off:0:1}" = "-" ] && offs=$((-offs))
      ;;
  esac
  cut=$(date -u -d "@$((CUTOFF + offs))" +%Y-%m-%dT%H:%M:%S)
  tmp=$(mktemp "$f.tamma.XXXXXX") || return 0
  # awk exits 3 on a line with another offset; the file is then left whole.
  if ! zcat -f -- "$f" | awk -v c="$cut" -v o="$off" '
    /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T/ {
      t = $1
      lo = (substr(t, length(t)) == "Z") ? "Z" : substr(t, length(t) - 5)
      if (lo != o) { bad = 1; exit }
      if (!keep && substr($0, 1, 19) >= c) keep = 1
    }
    keep
    END { if (bad) exit 3 }' >"$tmp"; then
    rm -f -- "$tmp"
    return 0
  fi
  if [ ! -s "$tmp" ]; then
    rm -f -- "$tmp"
    return 0
  fi
  if [[ "$f" == *.gz ]]; then
    if ! { gzip -9n <"$tmp" >"$tmp.gz" && mv -f -- "$tmp.gz" "$tmp"; }; then
      rm -f -- "$tmp" "$tmp.gz"
      return 0
    fi
  fi
  chown --reference="$f" -- "$tmp" && chmod --reference="$f" -- "$tmp" \
    && touch -r "$f" -- "$tmp" && mv -f -- "$tmp" "$f" && echo "trimmed $f"
  rm -f -- "$tmp" "$tmp.gz"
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
# rsyslog output (rsyslog is masked, so these files no longer change).
# 1. Same rule as install.sh: a file last written more than MAX_DAYS days ago
#    goes. Nothing newer than the limit is ever deleted.
RSYSLOG_FILES=(\( -name 'syslog*' -o -name 'auth.log*' -o -name 'kern.log*' -o -name 'mail.log*'
  -o -name 'mail.err*' -o -name 'user.log*' -o -name 'cron.log*' \))
find /var/log -maxdepth 1 -type f "${RSYSLOG_FILES[@]}" -mtime +"$MAX_DAYS" -print -delete \
  | sed 's/^/deleted /'
# 2. A remaining file can still start with lines older than the limit (rsyslog
#    rotated weekly). Drop those lines and keep the recent ones (recent
#    auth.log stays for forensics). Only while rsyslog is not running: the
#    file is rewritten, which is safe only when nothing appends to it.
if ! systemctl is-active --quiet rsyslog.service 2>/dev/null; then
  while IFS= read -r -d '' f; do
    trim_rsyslog "$f"
  done < <(find /var/log -maxdepth 1 -type f "${RSYSLOG_FILES[@]}" -print0)
fi
# Everything else under /var/log (rotated files, and plain files such as
# cloud-init-output.log that nothing rotates): deleted once not written for
# MAX_DAYS days. The login databases are bounded separately (logrotate for
# wtmp/btmp, lastlog below), and deleting them would break login accounting.
find /var/log -xdev \( -path /var/log/pods -o -path /var/log/journal \) -prune -o -type f \
  ! -name wtmp ! -name btmp ! -name lastlog ! -name faillog -mmin +"$MAX_MIN" \
  -print -exec rm -f -- {} + | sed 's/^/deleted /'
# lastlog keeps each account's last login (time, terminal, source address)
# until the next login. Clear only entries older than the limit; recent ones
# stay for forensics.
if [ -s /var/log/lastlog ] && command -v lastlog >/dev/null 2>&1; then
  lastlog -b "$MAX_DAYS" 2>/dev/null | awk 'NR > 1 && !/\*\*Never logged in\*\*/ { print $1 }' \
    | while IFS= read -r u; do
      lastlog -C -u "$u" >/dev/null 2>&1 && echo "cleared lastlog entry for $u"
    done
fi
exit 0
