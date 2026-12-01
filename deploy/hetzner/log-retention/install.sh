#!/bin/bash
# Installs the 30-day log retention on this host, as root. Used by node
# cloud-init, the Compose deploy workflow (on every deploy) and operators on
# existing nodes. See docs/HETZNER-DEPLOYMENT.md, "Log retention (30 days)".
#
# Idempotent: a second run changes nothing. It never fails because rsyslog or
# Docker is missing, rsyslog is already off, or files are already gone. It
# restarts journald only when the journald drop-in changed, and it never
# restarts Docker.
set -euo pipefail
cd "$(dirname "$0")"
MAX_DAYS="${TAMMA_LOG_MAX_DAYS:-30}"

# put SRC DEST MODE: install SRC at DEST unless DEST already has that content.
# Returns 0 when it wrote the file, 1 when nothing changed.
# put is called in && / || lists, where set -e is off, so a failure exits
# explicitly instead of being reported as "installed".
put() {
  if [ -f "$2" ] && cmp -s -- "$1" "$2"; then
    chmod "$3" -- "$2" || exit 1
    return 1
  fi
  install -D -m "$3" -- "$1" "$2" || exit 1
  echo "installed $2"
}

# divert FILE: move a package's file aside to FILE.disabled (a name logrotate
# skips) with dpkg-divert, so dpkg keeps its copy there on upgrades instead of
# asking about a changed conffile (which would stall unattended upgrades).
# Also done when the file is absent, so a later package install lands at
# FILE.disabled too. No-op if already diverted, or without dpkg.
divert() {
  command -v dpkg-divert >/dev/null 2>&1 || return 0
  if [ "$(dpkg-divert --truename "$1")" != "$1" ]; then
    return 0
  fi
  dpkg-divert --quiet --local --rename --divert "$1.disabled" --add "$1"
  echo "diverted $1 to $1.disabled"
}

units_changed=0
put tamma-log-retention.sh /usr/local/sbin/tamma-log-retention 0755 || true
put tamma-log-retention.service /etc/systemd/system/tamma-log-retention.service 0644 && units_changed=1
put tamma-log-retention.timer /etc/systemd/system/tamma-log-retention.timer 0644 && units_changed=1
# wtmp/btmp rotation: the logrotate package ships these files as conffiles.
divert /etc/logrotate.d/wtmp
divert /etc/logrotate.d/btmp
put logrotate-wtmp /etc/logrotate.d/wtmp 0644 || true
put logrotate-btmp /etc/logrotate.d/btmp 0644 || true

# journald: persistent storage, entries kept at most 30 days.
journald_changed=0
put journald-retention.conf /etc/systemd/journald.conf.d/50-tamma-retention.conf 0644 && journald_changed=1
if [ ! -d /var/log/journal ]; then
  # Storage=persistent creates it on restart; make sure that restart happens.
  journald_changed=1
fi

# rsyslog off: the journal is the only node log store. Masked, so a package
# upgrade or syslog.socket cannot start it again.
if systemctl cat rsyslog.service >/dev/null 2>&1; then
  if [ "$(systemctl is-enabled rsyslog.service 2>/dev/null || true)" != masked ]; then
    systemctl disable --now syslog.socket >/dev/null 2>&1 || true
    systemctl mask --now rsyslog.service >/dev/null 2>&1
    echo "rsyslog masked"
  fi
fi
# Stop logrotate from touching rsyslog's files (its postrotate would signal the
# stopped rsyslog and fail). With nothing writing or rotating them, each file's
# mtime stays fixed and the age rule below removes it once it is 30 days old.
divert /etc/logrotate.d/rsyslog

# Old rsyslog files go now; recent ones (incl. auth.log, kept for security
# forensics) stay until they pass the limit. The daily timer applies the same
# rule, so this does not depend on deploys.
find /var/log -maxdepth 1 -type f \
  \( -name 'syslog*' -o -name 'auth.log*' -o -name 'kern.log*' -o -name 'mail.log*' \
     -o -name 'mail.err*' -o -name 'user.log*' -o -name 'cron.log*' \) \
  -mtime +"$MAX_DAYS" -print -delete | sed 's/^/deleted /'

# Docker daemon log default (Compose host only; not bundled for K3s nodes).
if [ -f docker-log-defaults.sh ] && command -v dockerd >/dev/null 2>&1; then
  bash docker-log-defaults.sh || echo "WARNING: Docker log default not set" >&2
fi

if [ "$units_changed" = 1 ]; then
  systemctl daemon-reload
fi
if [ "$journald_changed" = 1 ]; then
  systemctl restart systemd-journald
  echo "journald restarted"
fi
systemctl enable --now tamma-log-retention.timer >/dev/null 2>&1
systemctl start --no-block tamma-log-retention.service
echo "tamma-log-retention installed"
